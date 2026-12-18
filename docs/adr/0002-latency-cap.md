# Added latency cap: 10 ms target, 15 ms hard cap, gated by Milestone 0

Competitive play is latency-sensitive, so the whole capture -> chain -> render path may add at most 15 ms over direct playback, with 10 ms as the target. Before any filter work, Milestone 0 measures the added delay on the target Windows 11 PC for each capture route, and the result gates the roadmap: <= 10 ms keeps Phase 1 (DSP) and Phase 2 (ML stage) viable; 10-15 ms allows Phase 1 only; > 15 ms forces a rethink (hardware loopback cable and exclusive-mode render).

## Consequences

- Milestone 0 is software-only because no loopback cable is available: it measures dT = T_bridged - T_direct using WASAPI endpoint loopback of the physical render device, shared mode, same rate and period, 10 runs per route, reporting median and p95. It also logs the shared-mode engine periods and tests VB-CABLE at Max Latency 512 and 1024.
- The DSP chain is limited to <= 1 ms lookahead, and any Phase-2 ML stage to roughly 5 ms, so they fit inside the cap.
