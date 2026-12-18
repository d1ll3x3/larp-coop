# RC5 local traffic test

## Baseline

Two RC4 mirror runs used different streets or populations and no control group. The first repeated 18 seconds of captured traffic for 120 seconds. The second captured 125 seconds before playing 120 seconds. The counts below are cumulative health samples, not individual collision events.

| RC4 run | Vehicle warps | Gate timeouts | Peak registered vehicle IDs | Peak live vehicles | Script vehicles after recovery |
| --- | ---: | ---: | ---: | ---: | ---: |
| Repeating | 244 | 164 | 153 | 78 | 69 |
| Continuous | 89 | 45 | 158 | 77 | 76 |

Returning to the original owner did not immediately return script usage to baseline (4 before the second run). Check teardown and model churn in further tests. Reaching the registered ID target does not prove that the correct number of cars is visible.

## RC5 checks

1. Repeat the continuous test in a comparable area from a stationary sidewalk position. Check the DLL header and Secondary role. Capture 125 seconds, replay 120 and observe 25 seconds of recovery.
2. Check stopped queues, adjacent lanes and ramps. During playback record wheel clipping, blocked cars and any new vehicle overlapping another body. Compare the traffic warp counts and gap distribution with visual observations. A timeout now retries loading. It no longer releases a road vehicle.
3. Watch newly visible pedestrians, drivers and passengers. Note whether an invalid pose occurs on foot, on a seat change or immediately after a vehicle disappears.
4. Repeat with a human driver before attributing replay artifacts to real sessions. A recording cannot react to local obstacles. The clearance check approximates bodies using positions and cannot guarantee shape separation for long vehicles.

## First RC5 live replay

The loaded DLL reported RC5. Across 105 seconds the mirror went from 75 live vehicles out of 158 registered to 8 out of 152. The log recorded 38 traffic warps. Script vehicle usage started at 3, peaked at 83 and ended the recovery window at 79. The player reported collisions, road clipping and T-poses. The automated replay completed but visual quality failed.

Investigate which handles occupy script slots after mirror retirement, and compare with a real guest before drawing conclusions about replay effects.
