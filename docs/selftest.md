# Audio selftest (`audio-win --selftest`)

The selftest checks whether a Windows PC's audio setup can run gamemix. It reads facts and changes nothing: it lists the audio endpoints, looks for VB-CABLE, checks formats, reads the engine periods, gets the Windows build and briefly registers a scratch thread with MMCSS. It never opens a stream, never touches the game or any other process, and needs no admin rights.

## Running it on the PC

Either:

- **CI artifact (no Rust needed):** open the latest green CI run for the PR or `main` on GitHub, download the `audio-win-selftest-windows` artifact, unzip it and run, from PowerShell in that folder:

  ```powershell
  .\audio-win.exe --selftest --json selftest-report.json
  ```

  Windows SmartScreen may warn because the binary is unsigned (code signing is deferred); choose "More info" > "Run anyway", or build it yourself.

- **From source:**

  ```powershell
  cargo run --release -p audio-win -- --selftest --json selftest-report.json
  ```

Before running it, plug in the headset, set it as the default output device, and install VB-CABLE if you want it checked. The report goes to the terminal; `--json <path>` also writes it as JSON.

## Exit codes

| Code | Status                 | Meaning                                                                  |
| ---- | ---------------------- | ------------------------------------------------------------------------ |
| 0    | `pass`                 | Every check passed.                                                      |
| 1    | `warn`                 | Usable, but something needs attention (e.g. VB-CABLE missing).           |
| 2    | `fail`                 | gamemix will not work as configured (e.g. default device not 48 kHz).    |
| 3    | `no_endpoints`         | No active audio device at all (normal on CI runners).                    |
| 4    | `unsupported_platform` | Not Windows.                                                             |
| 5    | (none)                 | The selftest could not finish, e.g. the JSON file could not be written. |
| 64   | (none)                 | Bad command line.                                                        |

`summary.exit_code` in the JSON always equals the process exit code (except 5 and 64, which produce no report).

## Checks

| Check                   | Pass                                                                 | Otherwise                                                                                                           |
| ----------------------- | -------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------- |
| `os_build`              | Build >= 20348, so WASAPI process loopback (the challenger route) is available. | `warn`: older build, VB-CABLE route only.                                                                  |
| `endpoints`             | At least one active render or capture endpoint.                      | `fail`, and the summary becomes `no_endpoints`.                                                                     |
| `endpoint_probe`        | (only listed on problems)                                            | `warn`: an active endpoint could not be fully read; see its `errors`.                                             |
| `default_render_format` | The default output device's mix format is 48000 Hz, 2 ch (float or int). | `fail`: change Sound settings > device > Properties > Advanced > Default Format to 48000 Hz. gamemix never converts. |
| `default_render_period` | The driver allows a shared-mode period below its default (low-latency `IAudioClient3`). | `warn`: only the default period (usually 10 ms) is available, which costs latency.                  |
| `vb_cable`              | "CABLE Input" (render) and "CABLE Output" (capture) are both active. | `warn`: install from https://vb-cable.com, or enable it if disabled.                                              |
| `vb_cable_format`       | Both VB-CABLE endpoints are 48000 Hz stereo.                         | `fail`: set both to 48000 Hz (Sound settings, and the VB-CABLE control panel).                                    |
| `mmcss`                 | A scratch thread registered as MMCSS "Pro Audio" and reverted.       | `fail`: the realtime thread could not get audio priority (is the "Multimedia Class Scheduler" service running?). |

VB-CABLE is recognised by endpoint name only: `CABLE Input` / `CABLE Output`, optionally followed by `(VB-Audio Virtual Cable)`, case-insensitive. The paid A+B/C+D cables (`CABLE-A Input`, ...) and renamed endpoints are not matched.

## JSON fields

Schema version 1 (`schema_version`; bumped when a field is removed or changes meaning).

- `tool_version`: `audio-win` version.
- `os.platform`, `os.version` (`major`, `minor`, `build` from `RtlGetVersion`), `os.version_error`.
- `process_loopback_eligible`: `os.version.build >= 20348`.
- `enumeration_error`: set if the endpoint list could not be read at all (e.g. the Windows Audio service is stopped); the summary is then `no_endpoints`.
- `endpoints[]`, one per render/capture endpoint in any state:
  - `id`: Windows endpoint ID; `name`: friendly name; `direction`: `render` | `capture`.
  - `state`: `active` | `disabled` | `not_present` | `unplugged` | `unknown`. Only active endpoints are probed further.
  - `default_roles`: subset of `console` (the "default device"), `multimedia`, `communications`.
  - `vb_cable`: `input` | `output` | `null`.
  - `mix_format`: shared-mode mix format: `sample_rate`, `channels`, `sample_type` (`float` | `int` | `unknown`), `bits_per_sample` (container), `valid_bits_per_sample`, `channel_mask`, `format_tag`.
  - `format_check`: `accepted`, `sample_type`, `reasons[]` (every broken rule), `message`.
  - `periods.device`: `IAudioClient::GetDevicePeriod`: `default_hns` / `minimum_hns` in 100 ns units plus `default_ms` / `minimum_ms`. The minimum applies to exclusive mode only.
  - `periods.engine`: `IAudioClient3::GetSharedModeEnginePeriod` for the mix format: `status` `ok` with `default_frames`, `fundamental_frames`, `min_frames`, `max_frames` and the same in ms (allowed low-latency periods are `min + k * fundamental <= max`); `not_supported` with `detail` (no `IAudioClient3`, or driver `E_NOTIMPL`); or `error` with `code` (HRESULT) and `message`.
  - `errors[]`: probe failures for this endpoint.
- `vb_cable`: `present` (both sides active), `input_id`, `output_id`, `inactive_ids` (matching endpoints that are disabled or absent).
- `default_render`: `id`, `name`, `format_check` of the default (console) output device.
- `mmcss`: `status` `registered` (`task_index`, `revert_error`) | `failed` (`code`, `message`) | `not_run` (`reason`).
- `checks[]`: `name`, `status` (`pass` | `warn` | `fail`), `message`.
- `summary`: `status`, `exit_code`, `message`.

## What to paste into the PR

Paste the whole `selftest-report.json` in a collapsed block, plus the summary line and the exit code:

````markdown
Selftest on the PC: `Summary: WARN: vb_cable (exit code 1)`

<details><summary>selftest-report.json</summary>

```json
...
```

</details>
````

The report contains device names and Windows endpoint IDs and nothing else about the PC. Look it over before posting in the public repo, and shorten any name you'd rather not share.
