# Beta 4 RC4 · 2.0.0-beta.4.4

Use protocol 30 on the server and every client. IPC remains at v28. RC2 and RC3 cannot join this build.

## Offline verification

- The Linux and Windows release builds passed package validation. Both archives contain the same DLL. All nine local SHA-256 checks passed.
- A server and two clients connected from the extracted Linux package. The launcher reported the RC4 version. Its tests passed with one campaign fixture skipped.
- Windows tests under Wine passed (505). Native Windows gameplay still needs testing.
- Cross-platform loopback passed. The extracted Windows join script connected to the Linux server under Wine.
- Before the release version bump, four client processes synchronized 1,640 active entities across simulated distances up to 5 km. Tests included packet loss and reconnection. These counts describe the network cache. They do not measure simultaneous on-screen entities.

## Two-minute private session

1. Start Full mode with matching builds. Meet on a busy street and compare a moving car and a nearby pedestrian.
2. Share a car, swap drivers twice, then park and exit. Check for sudden damage, explosions or mismatched collisions.
3. Reconnect one guest. Compare traffic again and check for duplicate cars or pedestrians. If anything goes wrong, export logs on both machines and note the time and who was driving.
