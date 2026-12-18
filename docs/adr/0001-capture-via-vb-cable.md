# Capture game audio through VB-CABLE

gamemix captures the game's output by having the user route the game to VB-CABLE (a Microsoft-signed virtual audio device) and reading that endpoint with WASAPI, then rendering the processed audio to the real headset. We chose this because it needs no driver of our own, no test-signing and no contact with the game process, so it is safe with anti-cheat. WASAPI process loopback on Windows 11 is the challenger; whichever route passes Milestone 0 with lower added latency becomes the default (see ADR-0002).

## Considered Options

- **VirtualDrivers/Virtual-Audio-Driver (MIT)**: its README requires Windows test-signing mode, and BattlEye refuses to run with test-signing on. Rejected.
- **Our own signed virtual audio driver (SysVAD fork)**: kernel-driver signing cost and maintenance, plus anti-cheat exposure. Rejected.
- **Custom APO inside `audiodg.exe`**: fragile across Windows updates and OEM enhancements, and the usual C++ framework (JUCE) is AGPL or paid. Rejected.
- **WASAPI process loopback**: zero install, but does not mute the game's own output (double audio) and has a coarser capture period. Kept as the measured challenger.

## Consequences

- The app never opens a handle to the game process, injects, or draws an overlay. Process IDs, if ever needed for loopback, come only from audio session enumeration.
- Users install VB-CABLE themselves (the app detects it and links to vb-cable.com) and route the game via Windows Settings > Volume mixer. Bundling is deferred.
