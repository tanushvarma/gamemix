# gamemix

Windows audio processor for competitive FPS (CS2 first) that turns down your own gunshots and footsteps and preserves enemy sounds. Works only on the game's output audio via OS routing (VB-CABLE); never touches the game process. Status: pre-alpha, Phase 1 in design.

## Development

Rust Cargo workspace:

| Crate | Purpose |
| --- | --- |
| `crates/dsp-core` | Pure-Rust, realtime-safe DSP: `AudioStage` trait, `Chain` with latency-compensated bypass crossfade, parameter smoothing, reference stages. No OS deps, no `unsafe`. |
| `crates/dsp-eval` | Offline CLI: `dsp-eval process --in a.wav --out b.wav --chain gain:-6` (48 kHz stereo only). Metrics land here later. |
| `crates/audio-win` | OS audio I/O traits (`CaptureSource`, `RenderSink`, `Clock`); WASAPI device layer on Windows (enumeration, format checks, periods, MMCSS) and the `audio-win --selftest` CLI ([docs/selftest.md](docs/selftest.md)). Streaming is not yet implemented. |
| `crates/app-ui` | Tray app (stub). |

```sh
cargo test --workspace
cargo test -p dsp-core --features gain-trace   # per-sample gain trace for evaluation
```

No game audio is ever committed here; tests synthesize their signals. Design: [docs/plan.md](docs/plan.md), decisions in [docs/adr](docs/adr), vocabulary in [GLOSSARY.md](GLOSSARY.md).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
