//! Seat transitions of mirrored occupants (RC7 sync plan, step 3: T-pose and seats).
//!
//! Pure, FFI-free. Three facts are kept apart, because a taken seat does not prove a seated pose:
//!
//! 1. **Owner intent** (what the server stream says): the vehicle and seat the owner shows.
//! 2. **Seat state here** (what the engine says): who sits in that seat locally.
//! 3. **Posture** (what the ped's own task trees say): an in-vehicle task, an exit in progress, or
//!    nothing vehicle-related (a seat without a seated pose: T-pose candidate).
//!
//! The planner issues at most one native seat transition per wait, then raises a **barrier**: no
//! further order until the transition is confirmed or the confirmation window expires. Only a
//! confirmed failure is retried, with backoff and a hard cap; after the cap it rests and starts
//! again later (never hides the ped). It never takes a seat held by someone else, never orders a
//! stand-still in the same tick as a seat placement, and never interrupts an exit in progress.

/// Who sits in the wanted seat here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Occupant {
    /// This ped.
    Me,
    /// Someone else (never taken).
    Other,
    Empty,
    /// The engine query failed: not proof of an empty seat.
    Unknown,
}

/// Posture read from the ped's task trees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Posture {
    /// An in-vehicle, boarding or warp-in task is running.
    VehicleTask,
    /// Leaving the vehicle (disembark task): never interrupted.
    Exiting,
    /// Trees readable and nothing vehicle-related: seat without seated pose.
    NoVehicleTask,
    /// Trees not readable.
    Unknown,
}

/// Task type ids read as vehicle posture. `0x0ba` is the live-labelled in-vehicle movement task
/// (seen on players and stand-ins); `0x09d` board, `0x0bc` warp into vehicle and `0x0a1` seat
/// shuffle come from the binary's task-command table; `0x0b9` belongs to the same vehicle transit
/// family. **Unverified for ambient AI occupants**: the posture probes of the next run decide.
pub const VEHICLE_POSTURE_TASKS: &[u16] = &[0x0ba, 0x09d, 0x0bc, 0x0a1, 0x0b9];
/// Disembark (`_TASK_DISEMBARK_VEHICLE`): an exit in progress.
pub const EXIT_TASK: u16 = 0x002;

/// Classifies a set of task type ids (all trees). `None` = trees unreadable.
pub fn posture_of(types: Option<&[u16]>) -> Posture {
    match types {
        None => Posture::Unknown,
        Some(t) if t.contains(&EXIT_TASK) => Posture::Exiting,
        Some(t) if t.iter().any(|x| VEHICLE_POSTURE_TASKS.contains(x)) => Posture::VehicleTask,
        Some(_) => Posture::NoVehicleTask,
    }
}

/// Window after a seat order before its result is judged (the placement may land next frame).
pub const CONFIRM_MS: f64 = 300.0;
/// Backoff after the first, second and further confirmed failures.
pub const BACKOFF_MS: [f64; 3] = [500.0, 1_000.0, 2_000.0];
/// Confirmed failures before resting.
pub const MAX_ATTEMPTS: u8 = 3;
/// Rest after [`MAX_ATTEMPTS`] failures, then a fresh cycle.
pub const REST_MS: f64 = 5_000.0;
/// Posture probes after a confirmed seat.
pub const PROBE_AT_MS: [f64; 2] = [1_500.0, 3_000.0];

/// What the caller should do this check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    /// One stand-still while waiting for a held seat (issued once per wait, never with a seat order).
    Stand,
    /// One native seat transition: non-immediate clear, then the seat placement.
    Seat,
    /// Read the task trees and report the posture with [`SeatPlan::posture`].
    Probe,
}

/// Something worth logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Note {
    Placed { attempt: u8, waited_ms: u32 },
    Failed { attempt: u8 },
    Resting,
    Busy,
    Posture { probe: u8, posture: Posture },
    /// Seated twice confirmed without a vehicle posture: one re-seat is allowed.
    PostureRetry,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Phase {
    #[default]
    Idle,
    Waiting { since: f64, stood: bool },
    InFlight { at: f64, since: f64 },
    Backoff { until: f64, since: f64 },
    Seated { at: f64, probes: u8, bad: u8, retried: bool },
    Resting { until: f64 },
}

/// Per-ped seat planner.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SeatPlan {
    want: Option<(u32, i8)>,
    phase: Phase,
    attempts: u8,
    posture_retried: bool,
}

impl SeatPlan {
    /// Forget everything (ped released, owner shows it on foot).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// `true` once the seat is confirmed here.
    pub fn seated(&self) -> bool {
        matches!(self.phase, Phase::Seated { .. })
    }

    /// One check. `want` = owner's `(vehicle key, seat)`; `occupant` = seat state here;
    /// `exiting` = the ped's trees show an exit in progress.
    pub fn step(&mut self, want: (u32, i8), occupant: Occupant, exiting: bool, now: f64) -> (Action, Option<Note>) {
        if self.want != Some(want) {
            // Driver change, seat swap or another vehicle: a new transition from scratch.
            *self = Self { want: Some(want), ..Self::default() };
        }
        if exiting && occupant != Occupant::Me {
            return (Action::None, None);
        }
        match (self.phase, occupant) {
            (Phase::Seated { at, probes, bad, retried }, Occupant::Me) => {
                if usize::from(probes) < PROBE_AT_MS.len() && now - at >= PROBE_AT_MS[usize::from(probes)] {
                    self.phase = Phase::Seated { at, probes: probes + 1, bad, retried };
                    return (Action::Probe, None);
                }
                (Action::None, None)
            }
            (Phase::InFlight { since, .. } | Phase::Backoff { since, .. } | Phase::Waiting { since, .. }, Occupant::Me) => {
                let attempt = self.attempts.max(1);
                self.phase = Phase::Seated { at: now, probes: 0, bad: 0, retried: self.posture_retried };
                self.attempts = 0;
                (Action::None, Some(Note::Placed { attempt, waited_ms: (now - since).max(0.0) as u32 }))
            }
            (_, Occupant::Me) => {
                self.phase = Phase::Seated { at: now, probes: 0, bad: 0, retried: self.posture_retried };
                (Action::None, None)
            }
            // Barrier: nothing new while a transition is in flight.
            (Phase::InFlight { at, since }, _) if now - at < CONFIRM_MS => {
                let _ = since;
                (Action::None, None)
            }
            (Phase::InFlight { since, .. }, _) => {
                self.attempts += 1;
                let attempt = self.attempts;
                if self.attempts >= MAX_ATTEMPTS {
                    self.phase = Phase::Resting { until: now + REST_MS };
                    self.attempts = 0;
                    return (Action::None, Some(Note::Resting));
                }
                let b = BACKOFF_MS[usize::from(attempt - 1).min(BACKOFF_MS.len() - 1)];
                self.phase = Phase::Backoff { until: now + b, since };
                (Action::None, Some(Note::Failed { attempt }))
            }
            (Phase::Resting { until }, _) if now < until => (Action::None, None),
            (Phase::Backoff { until, .. }, _) if now < until => (Action::None, None),
            (_, Occupant::Unknown) => (Action::None, None),
            (phase, Occupant::Other) => {
                // Held by someone else: wait, standing still once, never steal.
                match phase {
                    Phase::Waiting { stood: true, .. } => (Action::None, None),
                    Phase::Waiting { since, stood: false } => {
                        self.phase = Phase::Waiting { since, stood: true };
                        (Action::Stand, Some(Note::Busy))
                    }
                    _ => {
                        self.phase = Phase::Waiting { since: now, stood: true };
                        (Action::Stand, Some(Note::Busy))
                    }
                }
            }
            (phase, Occupant::Empty) => {
                let since = match phase {
                    Phase::Waiting { since, .. } | Phase::Backoff { since, .. } => since,
                    // A seat lost after being confirmed (ejected, shuffled): a new wait.
                    _ => now,
                };
                self.phase = Phase::InFlight { at: now, since };
                (Action::Seat, None)
            }
        }
    }

    /// Reports the posture read after an [`Action::Probe`]. Returns `Some(Note::PostureRetry)` when
    /// both probes confirmed a seat without vehicle posture and no re-seat was tried yet for this
    /// seat: the caller issues one [`Action::Seat`] (bounded: once per wanted seat).
    pub fn posture(&mut self, p: Posture) -> (Action, Note) {
        let Phase::Seated { at, probes, bad, retried } = self.phase else {
            return (Action::None, Note::Posture { probe: 0, posture: p });
        };
        let bad = bad + u8::from(p == Posture::NoVehicleTask);
        self.phase = Phase::Seated { at, probes, bad, retried };
        let note = Note::Posture { probe: probes, posture: p };
        if usize::from(probes) == PROBE_AT_MS.len() && usize::from(bad) == PROBE_AT_MS.len() && !retried {
            self.posture_retried = true;
            self.phase = Phase::Seated { at, probes, bad, retried: true };
            return (Action::Seat, Note::PostureRetry);
        }
        (Action::None, note)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAR: u32 = 77;

    #[test]
    fn late_spawn_into_a_free_seat_is_seated_with_one_order_and_no_stand_still() {
        let mut s = SeatPlan::default();
        assert_eq!(s.step((CAR, 0), Occupant::Empty, false, 0.0).0, Action::Seat);
        // Barrier: the next checks inside the confirmation window issue nothing.
        assert_eq!(s.step((CAR, 0), Occupant::Empty, false, 100.0).0, Action::None);
        assert_eq!(s.step((CAR, 0), Occupant::Empty, false, 250.0).0, Action::None);
        let (a, n) = s.step((CAR, 0), Occupant::Me, false, 280.0);
        assert_eq!(a, Action::None);
        assert!(matches!(n, Some(Note::Placed { attempt: 1, .. })));
        assert!(s.seated());
        // Seated: no orders, only the two posture probes.
        let mut probes = 0;
        for k in 0..40 {
            let (a, _) = s.step((CAR, 0), Occupant::Me, false, 300.0 + f64::from(k) * 100.0);
            assert_ne!(a, Action::Seat);
            assert_ne!(a, Action::Stand);
            probes += u32::from(a == Action::Probe);
        }
        assert_eq!(probes, 2);
    }

    #[test]
    fn a_held_seat_is_never_taken_and_gets_a_single_stand_still() {
        let mut s = SeatPlan::default();
        let mut stands = 0;
        for k in 0..20 {
            let (a, _) = s.step((CAR, -1), Occupant::Other, false, f64::from(k) * 500.0);
            assert_ne!(a, Action::Seat);
            stands += u32::from(a == Action::Stand);
        }
        assert_eq!(stands, 1);
        // Freed: seated without another stand-still in the same check.
        assert_eq!(s.step((CAR, -1), Occupant::Empty, false, 10_000.0).0, Action::Seat);
    }

    #[test]
    fn only_confirmed_failures_are_retried_with_backoff_and_a_cap() {
        let mut s = SeatPlan::default();
        let mut seats = Vec::new();
        let mut t = 0.0;
        while t < 9_000.0 {
            let (a, _) = s.step((CAR, 1), Occupant::Empty, false, t);
            if a == Action::Seat {
                seats.push(t);
            }
            t += 50.0;
        }
        // Attempts at 0, then after 300 ms confirm + 500 ms, then + 300 + 1000, then rest 5 s.
        assert_eq!(seats[0], 0.0);
        assert!(seats.len() >= 3, "{seats:?}");
        assert!((seats[1] - seats[0] - (CONFIRM_MS + BACKOFF_MS[0])).abs() <= 50.0, "{seats:?}");
        assert!((seats[2] - seats[1] - (CONFIRM_MS + BACKOFF_MS[1])).abs() <= 50.0, "{seats:?}");
        // After the third failure: rest, then a fresh cycle no earlier than REST_MS.
        if seats.len() > 3 {
            assert!(seats[3] - seats[2] >= CONFIRM_MS + REST_MS - 50.0, "{seats:?}");
        }
        assert!(seats.len() <= 5, "bounded: {seats:?}");
    }

    #[test]
    fn driver_change_resets_and_waits_for_the_other_ped_to_leave_the_seat() {
        // Ped A was the driver (-1); the owner now shows it as front passenger (0) while ped B,
        // the new driver, still sits in 0 here (the swap arrives in two updates).
        let mut a = SeatPlan::default();
        let _ = a.step((CAR, -1), Occupant::Empty, false, 0.0);
        let _ = a.step((CAR, -1), Occupant::Me, false, 300.0);
        assert!(a.seated());
        let (act, n) = a.step((CAR, 0), Occupant::Other, false, 1_000.0);
        assert_eq!((act, n), (Action::Stand, Some(Note::Busy)));
        assert!(!a.seated());
        // B moves to -1; seat 0 frees: A gets exactly one seat order.
        assert_eq!(a.step((CAR, 0), Occupant::Empty, false, 1_500.0).0, Action::Seat);
        assert_eq!(a.step((CAR, 0), Occupant::Empty, false, 1_600.0).0, Action::None);
        assert!(matches!(a.step((CAR, 0), Occupant::Me, false, 1_800.0).1, Some(Note::Placed { .. })));
    }

    #[test]
    fn an_exit_in_progress_is_never_interrupted_and_unknown_seats_are_not_empty() {
        let mut s = SeatPlan::default();
        for k in 0..10 {
            assert_eq!(s.step((CAR, 0), Occupant::Empty, true, f64::from(k) * 100.0).0, Action::None);
        }
        let mut s = SeatPlan::default();
        for k in 0..10 {
            assert_eq!(s.step((CAR, 0), Occupant::Unknown, false, f64::from(k) * 100.0).0, Action::None);
        }
    }

    #[test]
    fn a_seat_without_vehicle_posture_gets_one_reseat_only_after_two_probes() {
        let mut s = SeatPlan::default();
        let _ = s.step((CAR, 2), Occupant::Empty, false, 0.0);
        let _ = s.step((CAR, 2), Occupant::Me, false, 200.0);
        let mut t = 200.0;
        let mut retries = 0;
        for _ in 0..2 {
            loop {
                t += 100.0;
                if s.step((CAR, 2), Occupant::Me, false, t).0 == Action::Probe {
                    break;
                }
            }
            let (a, _) = s.posture(Posture::NoVehicleTask);
            retries += u32::from(a == Action::Seat);
        }
        assert_eq!(retries, 1, "exactly one re-seat after the second bad probe");
        // A good posture never triggers anything.
        let mut g = SeatPlan::default();
        let _ = g.step((CAR, 2), Occupant::Empty, false, 0.0);
        let _ = g.step((CAR, 2), Occupant::Me, false, 200.0);
        assert_eq!(g.posture(Posture::VehicleTask).0, Action::None);
    }

    #[test]
    fn four_occupants_with_a_foreign_seat_and_a_late_spawn() {
        // Seats -1..2; seat 1 held by a foreign ped; seat 2's ped spawns 2 s late.
        let mut plans = [SeatPlan::default(); 4];
        let mut seated = [false; 4];
        let mut seat_orders = [0u32; 4];
        let mut t = 0.0;
        while t < 4_000.0 {
            for (i, p) in plans.iter_mut().enumerate() {
                let seat = i as i8 - 1;
                if seat == 2 && t < 2_000.0 {
                    continue;
                }
                let occ = if seat == 1 { Occupant::Other } else if seated[i] { Occupant::Me } else { Occupant::Empty };
                let (a, _) = p.step((CAR, seat), occ, false, t);
                if a == Action::Seat {
                    seat_orders[i] += 1;
                    seated[i] = true; // placement lands
                }
            }
            t += 100.0;
        }
        assert_eq!(seat_orders, [1, 1, 0, 1]);
        assert!(plans[0].seated() && plans[1].seated() && plans[3].seated());
        assert!(!plans[2].seated());
    }

    #[test]
    fn posture_classification() {
        assert_eq!(posture_of(None), Posture::Unknown);
        assert_eq!(posture_of(Some(&[0x00e, 0x0ba])), Posture::VehicleTask);
        assert_eq!(posture_of(Some(&[0x002, 0x0ba])), Posture::Exiting);
        assert_eq!(posture_of(Some(&[0x00e, 0x010])), Posture::NoVehicleTask);
        assert_eq!(posture_of(Some(&[])), Posture::NoVehicleTask);
    }
}
