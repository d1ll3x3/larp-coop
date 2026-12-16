"""Offline checks for the one-game observer and synthetic false positives."""
import unittest
import one_game
from one_game import DECK_SEAT, DRIVER_SEAT, Observer


MODEL_SEDAN = "0x65a46d35b8a9cfad"
MODEL_COUPE = "0x3d45e1e69ec09232"


def snapshot(
    *,
    connected=True,
    stand_ins=1,
    local_valid=True,
    local_pos=(0.0, 0.0, 0.0),
    local_veh=0,
    local_seat=0,
    local_wanted=0,
    remote_present=True,
    remote_id=2,
    remote_pos=(12.0, 4.0, 0.0),
    remote_in_vehicle=False,
    remote_veh=0,
    remote_seat=0,
    vehicles=None,
    pop=None,
    zone_role=0,
    world_pop_peds_live=0,
    world_pop_vehs_live=0,
    party_wanted=0,
):
    remotes = []
    if remote_present:
        remotes.append({
            "id": remote_id,
            "pos": list(remote_pos),
            "in_vehicle": remote_in_vehicle,
            "vehicle_net_id": remote_veh,
            "seat": remote_seat,
        })
    return {
        "server_connected": connected,
        "zone_role": zone_role,
        "world_pop_peds_live": world_pop_peds_live,
        "world_pop_vehs_live": world_pop_vehs_live,
        "party_wanted": party_wanted,
        "local": {
            "valid": local_valid,
            "stand_ins": stand_ins,
            "pos": list(local_pos),
            "vehicle_net_id": local_veh,
            "seat": local_seat,
            "wanted_level": local_wanted,
        },
        "remotes": remotes,
        "vehicles": list(vehicles or []),
        "pop": dict(pop or {}),
    }


def mirror_snapshot(*, live_peds=4, live_vehs=2, party_wanted=0, local_wanted=0, **kwargs):
    params = dict(
        zone_role=2,
        pop={"owner_id": 2, "solo": False, "is_owner": False, "peds": 4, "vehs": 2},
        world_pop_peds_live=live_peds,
        world_pop_vehs_live=live_vehs,
        party_wanted=party_wanted,
        local_wanted=local_wanted,
    )
    params.update(kwargs)
    return snapshot(**params)


def shared_vehicle(
    net_id=5,
    owner_id=2,
    model=MODEL_SEDAN,
    kind="ground",
    pos=(12.0, 4.0, 0.3),
    age_ms=33,
):
    return {
        "net_id": net_id,
        "owner_id": owner_id,
        "model": model,
        "kind": kind,
        "pos": list(pos),
        "age_ms": age_ms,
    }


def feed_range(observer, start_s, count, step_s, factory):
    for i in range(count):
        t = start_s + i * step_s
        observer.observe(factory(i, t), now=t)


class SustainedFollowTests(unittest.TestCase):
    def test_sustained_follow_reports_duration_and_zero_gaps(self):
        observer = Observer("follow-owner", 2, expected_duration=6)
        feed_range(observer, 0.0, 25, 0.25, lambda i, t: snapshot())
        result = observer.finish()
        follow = result["presence"]["follow"]
        self.assertEqual(result["samples"], 25)
        self.assertEqual(result["total_frames"], 25)
        self.assertEqual(result["duration_s"], 6.0)
        self.assertEqual(follow["active_duration_s"], 6.0)
        self.assertEqual(follow["gap_count"], 0)
        self.assertEqual(follow["max_gap_s"], 0.0)
        self.assertEqual(follow["coverage_after_first"], 1.0)
        self.assertTrue(follow["present_at_end"])

    def test_rejects_single_frame_follow_appearance(self):
        observer = Observer("follow-owner", 2)
        self.assertTrue(observer.observe(snapshot(), now=0.0))
        with self.assertRaisesRegex(RuntimeError, "continuous samples"):
            observer.finish()

    def test_rejects_one_frame_appearance_followed_by_remote_absence(self):
        observer = Observer("follow-owner", 2)
        self.assertTrue(observer.observe(snapshot(), now=0.0))
        feed_range(observer, 0.25, 24, 0.25, lambda i, t: snapshot(remote_present=False, stand_ins=0))
        summary = observer.summary()
        follow = summary["presence"]["follow"]
        self.assertEqual(follow["active_frames"], 1)
        self.assertEqual(follow["active_duration_s"], 0.0)
        self.assertEqual(follow["gap_count"], 1)
        self.assertEqual(follow["max_gap_s"], 6.0)
        self.assertEqual(follow["trailing_gap_s"], 6.0)
        self.assertFalse(follow["present_at_end"])
        with self.assertRaises(RuntimeError):
            observer.finish()

    def test_rejects_one_frame_stand_in_followed_by_zero_stand_ins(self):
        observer = Observer("follow-owner", 2)
        observer.observe(snapshot(stand_ins=1), now=0.0)
        feed_range(observer, 0.25, 24, 0.25, lambda i, t: snapshot(stand_ins=0))
        summary = observer.summary()
        self.assertEqual(summary["presence"]["remote"]["active_frames"], 25)
        self.assertEqual(summary["presence"]["stand_in"]["active_frames"], 1)
        self.assertEqual(summary["presence"]["follow"]["active_duration_s"], 0.0)
        self.assertEqual(summary["presence"]["follow"]["max_gap_s"], 6.0)
        with self.assertRaises(RuntimeError):
            observer.finish()

    def test_rejects_one_frame_nearby_followed_by_far_peer(self):
        observer = Observer("follow-owner", 2)
        observer.observe(snapshot(remote_pos=(10.0, 0.0, 0.0)), now=0.0)
        feed_range(observer, 0.25, 24, 0.25, lambda i, t: snapshot(remote_pos=(120.0, 0.0, 0.0)))
        summary = observer.summary()
        self.assertEqual(summary["presence"]["stand_in"]["active_duration_s"], 6.0)
        self.assertEqual(summary["presence"]["nearby"]["active_frames"], 1)
        self.assertEqual(summary["presence"]["follow"]["active_duration_s"], 0.0)
        with self.assertRaises(RuntimeError):
            observer.finish()

    def test_rejects_large_mid_run_gap_and_reports_gap_size(self):
        observer = Observer("follow-owner", 2, min_duration=4.0, max_gap=2.0)
        feed_range(observer, 0.0, 13, 0.25, lambda i, t: snapshot())
        feed_range(observer, 3.25, 12, 0.25, lambda i, t: snapshot(remote_present=False, stand_ins=0))
        feed_range(observer, 6.25, 13, 0.25, lambda i, t: snapshot())
        summary = observer.summary()
        follow = summary["presence"]["follow"]
        self.assertEqual(follow["gap_count"], 1)
        self.assertEqual(follow["max_gap_s"], 3.25)
        self.assertEqual(summary["transitions"]["remote_disconnects"], 1)
        self.assertEqual(summary["transitions"]["remote_returns"], 1)
        with self.assertRaisesRegex(RuntimeError, "gap 3.25s exceeded limit"):
            observer.finish()

    def test_rejects_sparse_two_frame_polling_gap(self):
        observer = Observer("follow-owner", 2, min_duration=4.0, max_gap=2.0, max_sample_step=2.0)
        observer.observe(snapshot(), now=0.0)
        observer.observe(snapshot(), now=10.0)
        summary = observer.summary()
        follow = summary["presence"]["follow"]
        self.assertEqual(follow["active_duration_s"], 0.0)
        self.assertEqual(follow["sampling_gap_count"], 1)
        self.assertEqual(follow["max_gap_s"], 10.0)
        with self.assertRaisesRegex(RuntimeError, "below required"):
            observer.finish()

    def test_rejects_trailing_disappearance_after_sustained_follow(self):
        observer = Observer("follow-owner", 2, min_duration=4.0, max_gap=2.0)
        feed_range(observer, 0.0, 21, 0.25, lambda i, t: snapshot())
        feed_range(observer, 5.25, 4, 0.25, lambda i, t: snapshot(stand_ins=0))
        with self.assertRaisesRegex(RuntimeError, "vanished before completion"):
            observer.finish()

    def test_tolerates_startup_warmup_and_single_brief_blip(self):
        observer = Observer("follow-owner", 2, expected_duration=8, max_gap=2.0)
        feed_range(observer, 0.0, 5, 0.25, lambda i, t: snapshot(stand_ins=0))
        feed_range(observer, 1.25, 12, 0.25, lambda i, t: snapshot())
        observer.observe(snapshot(stand_ins=0), now=4.25)
        feed_range(observer, 4.5, 17, 0.25, lambda i, t: snapshot())
        result = observer.finish()
        follow = result["presence"]["follow"]
        self.assertEqual(follow["startup_delay_s"], 1.25)
        self.assertEqual(follow["gap_count"], 1)
        self.assertEqual(follow["max_gap_s"], 0.5)
        self.assertGreaterEqual(follow["active_duration_s"], 6.4)


class MirrorWorldTests(unittest.TestCase):
    def test_mirror_requires_live_world_pop_and_ordered_wanted_cycle(self):
        observer = Observer("mirror-host", 2)
        observer.observe(mirror_snapshot(party_wanted=0, local_wanted=0), now=0.0)
        observer.observe(mirror_snapshot(party_wanted=2, local_wanted=2), now=0.5)
        with self.assertRaises(RuntimeError):
            observer.finish()
        observer.observe(mirror_snapshot(party_wanted=0, local_wanted=0), now=1.0)
        result = observer.finish()
        self.assertIn("traffic", result["observed"])
        self.assertIn("wanted", result["observed"])
        self.assertIn("clear", result["observed"])
        self.assertEqual(result["presence"]["mirror_live"]["active_frames"], 3)

    def test_rejects_client_network_pop_without_live_game_entities(self):
        observer = Observer("mirror-host", 2)
        observer.observe(mirror_snapshot(live_peds=0, live_vehs=0, party_wanted=0, local_wanted=0), now=0.0)
        observer.observe(mirror_snapshot(live_peds=0, live_vehs=0, party_wanted=2, local_wanted=2), now=0.5)
        observer.observe(mirror_snapshot(live_peds=0, live_vehs=0, party_wanted=0, local_wanted=0), now=1.0)
        summary = observer.summary()
        self.assertEqual(summary["presence"]["mirror_net"]["active_frames"], 3)
        self.assertEqual(summary["presence"]["mirror_live"]["active_frames"], 0)
        with self.assertRaisesRegex(RuntimeError, "not live in game"):
            observer.finish()

    def test_rejects_owner_zone_masquerading_as_mirror_traffic(self):
        observer = Observer("mirror-host", 2)
        frame = snapshot(
            zone_role=1,
            pop={"owner_id": 2, "solo": False, "is_owner": True, "peds": 4, "vehs": 2},
            world_pop_peds_live=4,
            world_pop_vehs_live=2,
            party_wanted=0,
            local_wanted=0,
        )
        observer.observe(frame, now=0.0)
        observer.observe({**frame, "party_wanted": 2, "local": {**frame["local"], "wanted_level": 2}}, now=0.5)
        observer.observe(frame, now=1.0)
        with self.assertRaisesRegex(RuntimeError, "traffic"):
            observer.finish()

    def test_rejects_one_frame_live_mirror_followed_by_absence(self):
        observer = Observer("mirror-host", 2)
        observer.observe(mirror_snapshot(live_peds=4, live_vehs=2, party_wanted=0, local_wanted=0), now=0.0)
        observer.observe(mirror_snapshot(live_peds=0, live_vehs=0, party_wanted=2, local_wanted=2), now=0.5)
        observer.observe(mirror_snapshot(live_peds=0, live_vehs=0, party_wanted=0, local_wanted=0), now=1.0)
        with self.assertRaisesRegex(RuntimeError, "mirrored live traffic vanished"):
            observer.finish()

    def test_rejects_client_wanted_not_applied_to_local_game(self):
        observer = Observer("mirror-host", 2)
        observer.observe(mirror_snapshot(party_wanted=0, local_wanted=0), now=0.0)
        observer.observe(mirror_snapshot(party_wanted=2, local_wanted=0), now=0.5)
        observer.observe(mirror_snapshot(party_wanted=0, local_wanted=0), now=1.0)
        with self.assertRaisesRegex(RuntimeError, "local game wanted_level never matched"):
            observer.finish()

    def test_rejects_local_wanted_stuck_after_party_clear(self):
        observer = Observer("mirror-host", 2)
        observer.observe(mirror_snapshot(party_wanted=0, local_wanted=0), now=0.0)
        observer.observe(mirror_snapshot(party_wanted=2, local_wanted=2), now=0.5)
        observer.observe(mirror_snapshot(party_wanted=0, local_wanted=2), now=1.0)
        with self.assertRaisesRegex(RuntimeError, "stayed elevated"):
            observer.finish()

    def test_rejects_final_frame_only_live_traffic_over_36s(self):
        # 4 Hz over 36 s: completed wanted cycle (0 -> 2 -> 0) with nonzero traffic
        # only on the final frame has 0.0 s live duration and must fail.
        for kwargs in ({"expected_duration": 36}, {}):
            for net_only_on_last in (False, True):
                observer = Observer("mirror-host", 2, **kwargs)

                def make_frame(i, t):
                    wanted = 2 if 56 <= i < 92 else 0
                    is_last = i == 144
                    pop_count = (4, 2) if (is_last or not net_only_on_last) else (0, 0)
                    return mirror_snapshot(
                        pop={
                            "owner_id": 2,
                            "solo": False,
                            "is_owner": False,
                            "peds": pop_count[0],
                            "vehs": pop_count[1],
                        },
                        live_peds=4 if is_last else 0,
                        live_vehs=2 if is_last else 0,
                        party_wanted=wanted,
                        local_wanted=wanted,
                    )

                feed_range(observer, 0.0, 145, 0.25, make_frame)
                summary = observer.summary()
                self.assertEqual(summary["duration_s"], 36.0)
                self.assertIn("traffic", summary["observed"])
                self.assertIn("wanted", summary["observed"])
                self.assertIn("clear", summary["observed"])
                mirror_live = summary["presence"]["mirror_live"]
                self.assertEqual(mirror_live["active_frames"], 1)
                self.assertEqual(mirror_live["active_duration_s"], 0.0)
                self.assertTrue(mirror_live["present_at_end"])
                with self.assertRaisesRegex(RuntimeError, "continuous samples"):
                    observer.finish()

    def test_rejects_brief_tail_live_traffic_over_36s(self):
        # Two final frames (0.25 s live traffic over 36 s) are still not sustained.
        for kwargs in ({"expected_duration": 36}, {}):
            observer = Observer("mirror-host", 2, **kwargs)

            def make_frame(i, t):
                wanted = 2 if 56 <= i < 92 else 0
                is_tail = i >= 143
                return mirror_snapshot(
                    live_peds=4 if is_tail else 0,
                    live_vehs=2 if is_tail else 0,
                    party_wanted=wanted,
                    local_wanted=wanted,
                )

            feed_range(observer, 0.0, 145, 0.25, make_frame)
            summary = observer.summary()
            mirror_live = summary["presence"]["mirror_live"]
            self.assertEqual(mirror_live["active_frames"], 2)
            self.assertEqual(mirror_live["active_duration_s"], 0.25)
            with self.assertRaisesRegex(RuntimeError, "below required"):
                observer.finish()

    def test_accepts_sustained_live_traffic_over_36s_with_wanted_cycle(self):
        # 4 Hz over 36 s with realistic startup warmup, one brief 0.5 s blip,
        # sustained live mirrored traffic, and a completed 0 -> 2 -> 0 wanted cycle.
        for kwargs in ({"expected_duration": 36}, {}):
            observer = Observer("mirror-host", 2, **kwargs)

            def make_frame(i, t):
                wanted = 2 if 56 <= i < 92 else 0
                live = i >= 8 and i != 40
                return mirror_snapshot(
                    live_peds=4 if live else 0,
                    live_vehs=2 if live else 0,
                    party_wanted=wanted,
                    local_wanted=wanted,
                )

            feed_range(observer, 0.0, 145, 0.25, make_frame)
            result = observer.finish()
            self.assertEqual(result["duration_s"], 36.0)
            self.assertIn("traffic", result["observed"])
            self.assertIn("wanted", result["observed"])
            self.assertIn("clear", result["observed"])
            mirror_live = result["presence"]["mirror_live"]
            self.assertTrue(mirror_live["present_at_end"])
            self.assertEqual(mirror_live["startup_delay_s"], 2.0)
            self.assertEqual(mirror_live["active_frames"], 136)
            self.assertEqual(mirror_live["active_duration_s"], 33.5)
            self.assertEqual(mirror_live["gap_count"], 1)
            self.assertEqual(mirror_live["max_gap_s"], 0.5)
            self.assertGreaterEqual(mirror_live["coverage_after_first"], 0.95)


class VehicleSeatAndOwnerTests(unittest.TestCase):
    def test_driver_ride_and_clean_exit(self):
        observer = Observer("standin-combat", 2)
        observer.observe(
            snapshot(
                remote_in_vehicle=True,
                remote_veh=5,
                remote_seat=DRIVER_SEAT,
                vehicles=[shared_vehicle(net_id=5, owner_id=1)],
            ),
            now=0.0,
        )
        self.assertNotIn("ride", observer.seen)
        observer.observe(
            snapshot(
                remote_in_vehicle=True,
                remote_veh=5,
                remote_seat=DRIVER_SEAT,
                vehicles=[shared_vehicle(net_id=5, owner_id=2)],
            ),
            now=0.25,
        )
        with self.assertRaises(RuntimeError):
            observer.finish()
        observer.observe(
            snapshot(
                remote_in_vehicle=False,
                remote_veh=0,
                remote_seat=0,
                vehicles=[shared_vehicle(net_id=5, owner_id=2)],
            ),
            now=0.5,
        )
        result = observer.finish()
        self.assertIn("ride", result["observed"])
        self.assertIn("exit", result["observed"])
        self.assertEqual(len(result["transitions"]["owner_changes"]), 1)
        self.assertEqual(result["transitions"]["owner_changes"][0]["from"], 1)
        self.assertEqual(result["transitions"]["owner_changes"][0]["to"], 2)
        self.assertEqual(len(result["transitions"]["remote_seats"]), 1)

    def test_rejects_passenger_seat_as_driver_ride(self):
        observer = Observer("standin-combat", 2)
        observer.observe(
            snapshot(
                remote_in_vehicle=True,
                remote_veh=5,
                remote_seat=0,
                vehicles=[shared_vehicle(net_id=5, owner_id=2)],
            ),
            now=0.0,
        )
        observer.observe(snapshot(vehicles=[shared_vehicle(net_id=5, owner_id=2)]), now=0.25)
        self.assertNotIn("ride", observer.seen)
        with self.assertRaises(RuntimeError):
            observer.finish()

    def test_rejects_unstreamed_vehicle_slot_as_ride(self):
        observer = Observer("standin-combat", 2)
        observer.observe(
            snapshot(
                remote_in_vehicle=True,
                remote_veh=5,
                remote_seat=DRIVER_SEAT,
                vehicles=[shared_vehicle(net_id=5, owner_id=2, age_ms=-1)],
            ),
            now=0.0,
        )
        observer.observe(snapshot(vehicles=[shared_vehicle(net_id=5, owner_id=2, age_ms=-1)]), now=0.25)
        with self.assertRaisesRegex(RuntimeError, "never streamed VehicleState"):
            observer.finish()

    def test_rejects_stale_vehicle_id_on_exit(self):
        observer = Observer("standin-combat", 2)
        observer.observe(
            snapshot(
                remote_in_vehicle=True,
                remote_veh=5,
                remote_seat=DRIVER_SEAT,
                vehicles=[shared_vehicle(net_id=5, owner_id=2)],
            ),
            now=0.0,
        )
        observer.observe(
            snapshot(
                remote_in_vehicle=False,
                remote_veh=5,
                remote_seat=0,
                vehicles=[shared_vehicle(net_id=5, owner_id=2)],
            ),
            now=0.25,
        )
        self.assertNotIn("exit", observer.seen)
        with self.assertRaises(RuntimeError):
            observer.finish()

    def test_rejects_one_frame_stand_in_then_absence_in_combat_scenario(self):
        observer = Observer("standin-combat", 2)
        observer.observe(
            snapshot(
                stand_ins=1,
                remote_in_vehicle=True,
                remote_veh=5,
                remote_seat=DRIVER_SEAT,
                vehicles=[shared_vehicle(net_id=5, owner_id=2)],
            ),
            now=0.0,
        )
        observer.observe(snapshot(stand_ins=0), now=0.25)
        observer.observe(snapshot(stand_ins=0), now=0.5)
        with self.assertRaisesRegex(RuntimeError, "stand-in vanished"):
            observer.finish()

    def test_rejects_bookend_presence_with_low_mid_run_coverage(self):
        observer = Observer("standin-combat", 2, max_gap=2.0)
        observer.observe(
            snapshot(
                stand_ins=1,
                remote_in_vehicle=True,
                remote_veh=5,
                remote_seat=DRIVER_SEAT,
                vehicles=[shared_vehicle(net_id=5, owner_id=2)],
            ),
            now=0.0,
        )
        feed_range(observer, 0.25, 5, 0.25, lambda i, t: snapshot(stand_ins=0))
        observer.observe(snapshot(stand_ins=1), now=1.5)
        with self.assertRaisesRegex(RuntimeError, "coverage"):
            observer.finish()

    def test_rejects_duplicate_vehicle_net_id(self):
        observer = Observer("standin-combat", 2)
        v = shared_vehicle(net_id=5, owner_id=2)
        with self.assertRaisesRegex(RuntimeError, "duplicate vehicle net_id"):
            observer.observe(snapshot(vehicles=[v, dict(v)]), now=0.0)

    def test_rejects_colocated_duplicate_same_model_vehicle(self):
        observer = Observer("standin-combat", 2)
        v1 = shared_vehicle(net_id=5, owner_id=2, model=MODEL_SEDAN, pos=(10.0, 20.0, 0.3))
        v2 = shared_vehicle(net_id=6, owner_id=1, model=MODEL_SEDAN, pos=(11.0, 20.5, 0.3))
        with self.assertRaisesRegex(RuntimeError, "duplicate co-located shared vehicle"):
            observer.observe(snapshot(vehicles=[v1, v2]), now=0.0)

    def test_allows_same_model_apart_and_different_models_nearby(self):
        observer = Observer("standin-combat", 2)
        v_sedan_a = shared_vehicle(net_id=5, owner_id=2, model=MODEL_SEDAN, pos=(10.0, 20.0, 0.3))
        v_sedan_b = shared_vehicle(net_id=6, owner_id=1, model=MODEL_SEDAN, pos=(25.0, 20.0, 0.3))
        v_coupe = shared_vehicle(net_id=7, owner_id=1, model=MODEL_COUPE, pos=(11.0, 20.0, 0.3))
        observer.observe(
            snapshot(
                remote_in_vehicle=True,
                remote_veh=5,
                remote_seat=DRIVER_SEAT,
                vehicles=[v_sedan_a, v_sedan_b, v_coupe],
            ),
            now=0.0,
        )
        observer.observe(snapshot(vehicles=[v_sedan_a, v_sedan_b, v_coupe]), now=0.25)
        self.assertIn("exit", observer.finish()["observed"])

    def test_tracks_seat_handoff_and_rejects_sustained_same_seat_conflict(self):
        observer = Observer("standin-combat", 2)
        # Brief 1-frame overlap while swapping seats is tolerated and recorded,
        # and shared deck occupancy (seat 15) is never treated as a conflict.
        observer.observe(
            snapshot(
                local_veh=5,
                local_seat=0,
                remote_in_vehicle=True,
                remote_veh=5,
                remote_seat=DRIVER_SEAT,
                vehicles=[shared_vehicle(net_id=5, owner_id=2)],
            ),
            now=0.0,
        )
        observer.observe(
            snapshot(
                local_veh=5,
                local_seat=DRIVER_SEAT,
                remote_in_vehicle=True,
                remote_veh=5,
                remote_seat=DRIVER_SEAT,
                vehicles=[shared_vehicle(net_id=5, owner_id=1)],
            ),
            now=0.25,
        )
        observer.observe(
            snapshot(
                local_veh=5,
                local_seat=DRIVER_SEAT,
                remote_in_vehicle=True,
                remote_veh=5,
                remote_seat=0,
                vehicles=[shared_vehicle(net_id=5, owner_id=1)],
            ),
            now=0.5,
        )
        observer.observe(
            snapshot(
                local_veh=5,
                local_seat=DECK_SEAT,
                remote_in_vehicle=False,
                remote_veh=0,
                remote_seat=DECK_SEAT,
                vehicles=[shared_vehicle(net_id=5, owner_id=1)],
            ),
            now=0.75,
        )
        result = observer.finish()
        self.assertEqual(result["transitions"]["seat_conflicts"], 1)
        self.assertEqual(len(result["transitions"]["local_seats"]), 2)
        self.assertEqual(len(result["transitions"]["remote_seats"]), 2)

        bad = Observer("standin-combat", 2)
        for i in range(3):
            bad.observe(
                snapshot(
                    local_veh=5,
                    local_seat=DRIVER_SEAT,
                    remote_in_vehicle=True,
                    remote_veh=5,
                    remote_seat=DRIVER_SEAT,
                    vehicles=[shared_vehicle(net_id=5, owner_id=2)],
                ),
                now=i * 0.25,
            )
        bad.observe(snapshot(), now=0.75)
        with self.assertRaisesRegex(RuntimeError, "conflicting same-seat occupancy"):
            bad.finish()


class DisconnectAndReturnTests(unittest.TestCase):
    def test_clean_peer_disconnect_vehicle_migration_and_return(self):
        observer = Observer("disconnect-return", 2, min_duration=1.0)
        # Initial presence: peer owns veh #5.
        feed_range(
            observer,
            0.0,
            4,
            0.25,
            lambda i, t: snapshot(stand_ins=1, vehicles=[shared_vehicle(net_id=5, owner_id=2)]),
        )
        # Peer disconnects: 1-tick stand-in cleanup grace, then cleared; veh #5 migrates to local #1.
        observer.observe(
            snapshot(remote_present=False, stand_ins=1, vehicles=[shared_vehicle(net_id=5, owner_id=2)]),
            now=1.0,
        )
        feed_range(
            observer,
            1.25,
            4,
            0.25,
            lambda i, t: snapshot(
                remote_present=False,
                stand_ins=0,
                vehicles=[shared_vehicle(net_id=5, owner_id=1)],
            ),
        )
        # Peer returns and stand-in recovers continuously.
        feed_range(
            observer,
            2.25,
            6,
            0.25,
            lambda i, t: snapshot(
                remote_present=True,
                stand_ins=1,
                vehicles=[shared_vehicle(net_id=5, owner_id=1)],
            ),
        )
        result = observer.finish()
        self.assertEqual(result["transitions"]["remote_disconnects"], 1)
        self.assertEqual(result["transitions"]["remote_returns"], 1)
        self.assertEqual(result["transitions"]["max_orphan_streak"], 1)
        self.assertEqual(len(result["transitions"]["owner_changes"]), 1)
        self.assertEqual(result["presence"]["post_return_stand_in"]["active_duration_s"], 1.25)

    def test_rejects_orphan_stand_in_persisting_on_disconnect(self):
        observer = Observer("disconnect-return", 2)
        observer.observe(snapshot(stand_ins=1), now=0.0)
        observer.observe(snapshot(remote_present=False, stand_ins=1), now=0.25)
        observer.observe(snapshot(remote_present=False, stand_ins=1), now=0.5)
        observer.observe(snapshot(remote_present=True, stand_ins=1), now=0.75)
        with self.assertRaisesRegex(RuntimeError, "orphan stand-in"):
            observer.finish()

    def test_disconnect_requires_mirror_entities_to_clear_when_previously_mirrored(self):
        bad = Observer("disconnect-return", 2)
        bad.observe(mirror_snapshot(live_peds=4, live_vehs=2), now=0.0)
        bad.observe(
            snapshot(remote_present=False, stand_ins=0, world_pop_peds_live=4, world_pop_vehs_live=2),
            now=0.25,
        )
        bad.observe(mirror_snapshot(live_peds=4, live_vehs=2), now=0.5)
        with self.assertRaisesRegex(RuntimeError, "mirror-cleared"):
            bad.finish()

        good = Observer("disconnect-return", 2)
        good.observe(mirror_snapshot(live_peds=4, live_vehs=2), now=0.0)
        good.observe(
            snapshot(remote_present=False, stand_ins=0, world_pop_peds_live=0, world_pop_vehs_live=0),
            now=0.25,
        )
        good.observe(mirror_snapshot(live_peds=4, live_vehs=2), now=0.5)
        self.assertIn("mirror-cleared", good.finish()["observed"])

    def test_rejects_network_return_without_stand_in_recovery(self):
        observer = Observer("disconnect-return", 2)
        observer.observe(snapshot(stand_ins=1), now=0.0)
        observer.observe(snapshot(remote_present=False, stand_ins=0), now=0.25)
        observer.observe(snapshot(remote_present=True, stand_ins=0), now=0.5)
        observer.observe(snapshot(remote_present=True, stand_ins=0), now=0.75)
        with self.assertRaisesRegex(RuntimeError, "stand-in-recovered"):
            observer.finish()

    def test_rejects_one_frame_return_followed_by_absence(self):
        observer = Observer("disconnect-return", 2, min_duration=1.0)
        observer.observe(snapshot(stand_ins=1), now=0.0)
        observer.observe(snapshot(remote_present=False, stand_ins=0), now=0.25)
        observer.observe(snapshot(remote_present=True, stand_ins=1), now=0.5)
        observer.observe(snapshot(remote_present=False, stand_ins=0), now=0.75)
        observer.observe(snapshot(remote_present=False, stand_ins=0), now=1.0)
        with self.assertRaisesRegex(RuntimeError, "post-return stand-in vanished"):
            observer.finish()

    def test_local_client_disconnect_and_reconnect_when_explicitly_allowed(self):
        observer = Observer("disconnect-return", 2, allow_server_disconnect=True, min_duration=0.5)
        observer.observe(snapshot(connected=True, stand_ins=1), now=0.0)
        observer.observe(snapshot(connected=False, remote_present=False, stand_ins=0), now=0.25)
        observer.observe(snapshot(connected=False, remote_present=False, stand_ins=0), now=0.5)
        feed_range(observer, 0.75, 4, 0.25, lambda i, t: snapshot(connected=True, stand_ins=1))
        result = observer.finish()
        self.assertIn("disconnect", result["observed"])
        self.assertIn("return", result["observed"])

    def test_missing_duplicate_and_disconnected_invariants(self):
        observer = Observer("follow-owner", 2)
        frame = snapshot()
        frame["remotes"] *= 2
        with self.assertRaisesRegex(RuntimeError, "duplicate peer"):
            observer.observe(frame, now=0.0)
        self.assertFalse(observer.observe(snapshot(remote_present=False, stand_ins=0), now=0.25))
        with self.assertRaisesRegex(RuntimeError, "game client disconnected"):
            observer.observe(snapshot(connected=False, remote_present=False, stand_ins=0), now=0.5)


class MovementMatrixObserverTests(unittest.TestCase):
    def _matrix_frame(
        self,
        *,
        remote_pos=(0.0, 4.5, 0.0),
        heading=0.0,
        paused=False,
        in_vehicle=False,
        veh_id=0,
        seat=0,
        vehicles=None,
        flags=0,
        vel=(0.0, 0.0, 0.0),
        move_speed=0.0,
        scenario_hash=0,
        weapon_hash=0,
        shots=0,
        include_telemetry=True,
    ):
        frame = snapshot(
            remote_pos=remote_pos,
            remote_in_vehicle=in_vehicle,
            remote_veh=veh_id,
            remote_seat=seat,
            vehicles=vehicles,
        )
        r = frame["remotes"][0]
        r["heading"] = heading
        r["paused"] = paused
        if include_telemetry:
            eff_flags = flags
            if paused:
                eff_flags |= one_game.PFLAG_PAUSED
            if in_vehicle:
                eff_flags |= one_game.PFLAG_IN_VEHICLE
            r["flags"] = eff_flags
            r["vel"] = list(vel)
            r["move_speed"] = move_speed
            r["scenario_hash"] = f"{scenario_hash:#x}"
            r["weapon_hash"] = f"{weapon_hash:#x}"
            r["shots"] = shots
        return frame

    def _full_passing_frames(self):
        veh = shared_vehicle(net_id=9, owner_id=2, pos=(2.8, 6.0, 0.0))
        smoke = one_game.SCENARIO_SMOKING_HASH
        return [
            # Phase 1: Sprint moving (>= 4.5 m/s)
            (0.0, self._matrix_frame(remote_pos=(-14.0, 4.5, 0.0), heading=4.71, flags=one_game.PFLAG_SPRINT, vel=(5.6, 0.0, 0.0), move_speed=5.6)),
            (1.0, self._matrix_frame(remote_pos=(-4.0, 4.5, 0.0), heading=4.71, flags=one_game.PFLAG_SPRINT, vel=(5.6, 0.0, 0.0), move_speed=5.6)),
            # Phase 2a: Post-COAST_MS zero-speed preserved SPRINT
            (2.0, self._matrix_frame(remote_pos=(15.4, 4.5, 0.0), heading=4.71, flags=one_game.PFLAG_SPRINT, vel=(0.0, 0.0, 0.0), move_speed=0.0)),
            # Phase 2b-2c: PAUSED -> resume + 90 deg turn
            (3.0, self._matrix_frame(remote_pos=(15.4, 4.5, 0.0), heading=4.71, paused=True)),
            (4.0, self._matrix_frame(remote_pos=(15.4, 4.5, 0.0), heading=3.14, paused=False)),
            # Phase 3: Slow walk (0.45 m/s)
            (5.0, self._matrix_frame(remote_pos=(14.95, 4.5, 0.0), heading=1.57, vel=(-0.45, 0.0, 0.0), move_speed=0.45)),
            # Phase 4: Standing crouch ON -> standing crouch OFF -> crouch-walk
            (6.0, self._matrix_frame(remote_pos=(0.0, 4.5, 0.0), heading=3.14, flags=one_game.PFLAG_CROUCH)),
            (7.0, self._matrix_frame(remote_pos=(0.0, 4.5, 0.0), heading=3.14, flags=0)),
            (8.0, self._matrix_frame(remote_pos=(1.25, 4.5, 0.0), heading=4.71, flags=one_game.PFLAG_CROUCH, vel=(1.25, 0.0, 0.0), move_speed=1.25)),
            # Phase 5: Standing jump & running jump
            (9.0, self._matrix_frame(remote_pos=(1.625, 4.5, 0.0), heading=3.14, flags=one_game.PFLAG_JUMPING, vel=(0.0, 0.0, 2.2), move_speed=0.0)),
            (10.0, self._matrix_frame(remote_pos=(-0.5, 4.5, 0.0), heading=1.57, flags=one_game.PFLAG_JUMPING, vel=(-2.625, 0.0, 2.2), move_speed=2.625)),
            # Phase 6: Scenario approach -> cancel -> smoking hold -> normal exit
            (11.0, self._matrix_frame(remote_pos=(1.1, 4.5, 0.0), heading=3.14, flags=one_game.PFLAG_SCENARIO, scenario_hash=smoke)),
            (12.0, self._matrix_frame(remote_pos=(2.5, 4.5, 0.0), heading=4.71, flags=0, vel=(1.5, 0.0, 0.0), move_speed=1.5)),
            (13.0, self._matrix_frame(remote_pos=(3.05, 4.5, 0.0), heading=3.14, flags=one_game.PFLAG_SCENARIO, scenario_hash=smoke)),
            (14.0, self._matrix_frame(remote_pos=(3.05, 4.5, 0.0), heading=3.14, flags=0)),
            # Phase 7: Unarmed parked sedan ride & calm exit (dz = 0.0)
            (15.0, self._matrix_frame(remote_pos=(2.8, 6.0, 0.0), heading=1.57, in_vehicle=True, veh_id=9, seat=DRIVER_SEAT, vehicles=[veh])),
            (16.0, self._matrix_frame(remote_pos=(0.5, 4.5, 0.0), heading=3.14, in_vehicle=False, veh_id=0, seat=0, vehicles=[veh])),
        ]

    def test_movement_matrix_passes_with_full_on_foot_telemetry_and_vehicle_exit(self):
        observer = Observer("movement-matrix", 2, expected_duration=34)
        for ts, frame in self._full_passing_frames():
            observer.observe(frame, now=ts)
        result = observer.finish()
        self.assertEqual(result["scenario"], "movement-matrix")
        expected = (
            "stand-in", "motion", "turn", "sprint", "coast-stop",
            "pause", "resume", "slow-walk",
            "crouch-still", "crouch-off", "crouch-walk",
            "jump-still", "jump-moving",
            "scenario-approach", "scenario-cancel", "scenario-hold", "scenario-exit",
            "ride", "exit",
        )
        for key in expected:
            self.assertIn(key, result["observed"])
        self.assertGreaterEqual(result["movement"]["travel_m"], 10.0)
        self.assertGreaterEqual(result["movement"]["heading_turn_rad"], 0.7)
        self.assertGreaterEqual(result["movement"]["max_sprint_speed_mps"], 5.0)
        self.assertTrue(result["movement"]["paused_seen"])
        self.assertTrue(result["movement"]["resumed_after_pause"])
        self.assertTrue(result["movement"]["unarmed_verified"])
        self.assertTrue(result["movement"]["no_fabricated_geom_flags"])
        self.assertTrue(result["movement"]["fast_crouch_tap_visual_only"])
        self.assertTrue(result["movement"]["visual_verification_required"])
        self.assertTrue(result["movement"]["pending_visual_checks"])

    def test_movement_matrix_fails_closed_on_missing_telemetry_weapons_or_geom_flags(self):
        # Older client JSON without flags/vel/weapon fields must fail closed, never pass blind.
        obs_missing = Observer("movement-matrix", 2, expected_duration=34)
        with self.assertRaisesRegex(RuntimeError, "missing remote movement telemetry fields"):
            obs_missing.observe(self._matrix_frame(include_telemetry=False), now=0.0)

        # Armed remote peer fails closed immediately.
        obs_armed = Observer("movement-matrix", 2, expected_duration=34)
        with self.assertRaisesRegex(RuntimeError, "armed"):
            obs_armed.observe(self._matrix_frame(weapon_hash=0x362C337E), now=0.0)

        # Gunfire fails closed immediately.
        obs_shots = Observer("movement-matrix", 2, expected_duration=34)
        with self.assertRaisesRegex(RuntimeError, "fired"):
            obs_shots.observe(self._matrix_frame(shots=1), now=0.0)

        # Fabricated CLIMBING or SWIMMING flags fail closed immediately.
        for bad_flag in (one_game.PFLAG_CLIMBING, one_game.PFLAG_SWIMMING):
            obs_geom = Observer("movement-matrix", 2, expected_duration=34)
            with self.assertRaisesRegex(RuntimeError, "fabricated geometry-dependent"):
                obs_geom.observe(self._matrix_frame(flags=bad_flag), now=0.0)

    def test_movement_matrix_rejects_missing_phases_or_incomplete_transitions(self):
        # Missing motion/flags fails closed.
        static_obs = Observer("movement-matrix", 2, expected_duration=34)
        for i in range(6):
            static_obs.observe(self._matrix_frame(remote_pos=(0.0, 4.5, 0.0), heading=0.0), now=i * 0.5)
        with self.assertRaisesRegex(RuntimeError, "missing game observations"):
            static_obs.finish()

        # Dropping a single required phase (e.g., coast-stop, crouch-off, jump-still, or scenario-hold) fails closed.
        base = self._full_passing_frames()
        for drop_idx, expected_missing in (
            (2, "coast-stop"),
            (7, "crouch-off"),
            (9, "jump-still"),
            (13, "scenario-hold"),
        ):
            obs = Observer("movement-matrix", 2, expected_duration=34)
            for idx, (ts, frame) in enumerate(base):
                if idx == drop_idx:
                    continue
                obs.observe(frame, now=ts)
            with self.assertRaisesRegex(RuntimeError, expected_missing):
                obs.finish()

        # Stuck paused without resume fails closed.
        paused_only = Observer("movement-matrix", 2, expected_duration=34)
        veh = shared_vehicle(net_id=9, owner_id=2, pos=(2.8, 6.0, 0.0))
        paused_only.observe(self._matrix_frame(remote_pos=(-10.0, 4.5, 0.0), heading=0.0), now=0.0)
        paused_only.observe(self._matrix_frame(remote_pos=(6.0, 4.5, 0.0), heading=2.0), now=1.0)
        paused_only.observe(self._matrix_frame(remote_pos=(6.0, 4.5, 0.0), heading=2.0, in_vehicle=True, veh_id=9, seat=DRIVER_SEAT, vehicles=[veh]), now=2.0)
        paused_only.observe(self._matrix_frame(remote_pos=(0.0, 4.5, 0.0), heading=3.14, paused=True, vehicles=[veh]), now=3.0)
        with self.assertRaisesRegex(RuntimeError, "resume"):
            paused_only.finish()


if __name__ == "__main__":
    unittest.main()
