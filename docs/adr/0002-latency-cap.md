# Added latency cap: 10 ms target, 15 ms hard cap, gated by Milestone 0

Competitive play is latency-sensitive, so the whole capture -> chain -> render path may add at most 15 ms over direct playback (hard cap), with 10 ms total added latency (capture route + chain + render) as the design target. Milestone 0 measures the added I/O delay of each capture route on the target Windows 11 PC, and that measurement is the gate: an I/O route at <= 10 ms keeps Phase 1 (DSP) and Phase 2 (ML stage) viable; 10-15 ms allows Phase 1 only; > 15 ms forces a rethink (hardware loopback cable and exclusive-mode render).

## Consequences

- Milestone 0 is software-only because no loopback cable is available: it measures dT = T_bridged - T_direct using WASAPI endpoint loopback of the physical render device, shared mode, same rate and period, 10 runs per route, reporting median and p95. It also logs the shared-mode engine periods and tests VB-CABLE at Max Latency 512 and 1024.
- The DSP chain is limited to <= 1 ms lookahead, and any Phase-2 ML stage to roughly 5 ms, so they fit inside the cap.
- Mac-only DSP work (synthetic signals) proceeds before Milestone 0 runs, because the PC is not available yet (plan, "Order change"). Accepted risk: if both capture routes miss 15 ms, Phase 2 gets harder; the DSP work still stands.
