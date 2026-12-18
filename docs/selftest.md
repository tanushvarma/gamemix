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
| 3    | `no_endpoints`         | No active audio device, or the Windows Audio service is stopped (normal on CI runners). |
| 4    | `unsupported_platform` | Not Windows.                                                             |
| 5    | `probe_timeout`        | The device probes did not answer within 60 s (a hung driver). OS facts are still reported. |
| 5    | `probe_error`          | The device probes crashed or could not start, or endpoint enumeration failed with an unexpected error (anything other than "audio service not running"). |
| 5    | (none)                 | The JSON file could not be written, or stdout failed (a closed pipe is ignored). |
| 64   | (none)                 | Bad command line.                                                        |

`summary.exit_code` in the JSON always equals the process exit code, except when the JSON itself could not be written (5) and for 64, which produces no report. The JSON is written before anything is printed. CI accepts only 3, or 0/1 if a runner happens to have a device; 5 fails the job.

## Checks

| Check                   | Pass                                                                 | Otherwise                                                                                                           |
| ----------------------- | -------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------- |
| `probe`                 | (only listed on problems)                                            | `fail`: the device probes timed out or crashed; the summary becomes `probe_timeout` / `probe_error`.               |
| `os_build`              | Build >= 20348, so WASAPI process loopback (the challenger route) is available. | `warn`: older build, VB-CABLE route only.                                                                  |
| `endpoints`             | At least one active render or capture endpoint.                      | `fail`, and the summary becomes `no_endpoints`.                                                                     |
| `endpoint_enumeration`  | (only listed on problems)                                            | `warn`: one flow (render or capture) could not be listed; the other flow's endpoints are still reported.         |
| `endpoint_probe`        | (only listed on problems)                                            | `warn`: an active endpoint could not be fully read; see its `errors`.                                             |
| `default_render_format` | The default output device's mix format is 48000 Hz, 2 ch (float or int). | `fail`: change Sound settings > device > Properties > Advanced > Default Format to 48000 Hz. gamemix never converts. |
| `default_render_period` | The driver allows a shared-mode period below its default (low-latency `IAudioClient3`). | `warn`: only the default period (usually 10 ms) is available, which costs latency.                  |
| `vb_cable`              | "CABLE Input" (render) and "CABLE Output" (capture) are both active. | `warn`: install from https://vb-cable.com, or enable it if disabled.                                              |
| `vb_cable_format`       | Both VB-CABLE endpoints are active and 48000 Hz stereo.              | `fail`: an active cable endpoint is refused; set it to 48000 Hz stereo (Sound settings, and the VB-CABLE control panel). `warn`: only one side is active, so the pair cannot be vouched for. |
| `mmcss`                 | A scratch thread registered as MMCSS "Pro Audio" and reverted.       | `fail`: the realtime thread could not get audio priority (is the "Multimedia Class Scheduler" service running?). |

VB-CABLE is recognised by endpoint name only: exactly `CABLE Input` (render) / `CABLE Output` (capture), case-insensitive and ignoring extra whitespace, optionally followed by any parenthesised interface name such as `(VB-Audio Virtual Cable)`. The paid A+B/C+D cables (`CABLE-A Input`, ...), names that merely contain the words, and renamed endpoints are not matched. An endpoint with an empty friendly name gets an entry in its `errors`.

A format refusal names the failing property and its fix: a wrong rate points to the device's Advanced > Default Format; a channel count other than 2 (e.g. 7.1 or Spatial sound) points to setting Stereo and turning Spatial sound off; float formats must be 32-bit with 32 valid bits, and integer formats may not claim more valid bits than their container.

## JSON fields

Schema version 1 (`schema_version`; bumped when a field is removed or changes meaning).

- `tool_version`: `audio-win` version.
- `os.platform`, `os.version` (`major`, `minor`, `build` from `RtlGetVersion`), `os.version_error`.
- `process_loopback_eligible`: `os.version.build >= 20348`.
- `probe_failure`: `null`, or `kind` (`timeout` | `panicked` | `spawn_failed`) and `message` when the device probe thread did not deliver. `os` is gathered separately and is still filled in.
- `enumeration_errors[]`: `direction` (`render` | `capture` | `null` when enumeration could not start at all) and `error` (`code`, `message`). With no active endpoints, only `AUDCLNT_E_SERVICE_NOT_RUNNING` (0x88890010) counts as `no_endpoints`; any other error is `probe_error`.
- `endpoints[]`, one per render/capture endpoint in any state:
  - `id`: Windows endpoint ID; `name`: friendly name; `direction`: `render` | `capture`.
  - `state`: `active` | `disabled` | `not_present` | `unplugged` | `unknown`. Only active endpoints are probed further.
  - `default_roles`: subset of `console` (the "default device"), `multimedia`, `communications`.
  - `vb_cable`: `input` | `output` | `null`.
  - `format_source`: `mix_format` (`IAudioClient::GetMixFormat`; render endpoints and VB-CABLE Output) or `device_format_property` (`PKEY_AudioEngine_DeviceFormat` from the property store; other capture endpoints, so no microphone is activated).
  - `mix_format`: shared-mode format from `format_source`: `sample_rate`, `channels`, `sample_type` (`float` | `int` | `unknown`), `bits_per_sample` (container), `valid_bits_per_sample`, `channel_mask`, `format_tag`.
  - `format_check`: `accepted`, `sample_type`, `reasons[]` (every broken rule), `message`.
  - `periods` (render endpoints and VB-CABLE Output only; `null` for other capture endpoints). `periods.device`: `IAudioClient::GetDevicePeriod`: `default_hns` / `minimum_hns` in 100 ns units plus `default_ms` / `minimum_ms`. The minimum applies to exclusive mode only.
  - `periods.engine`: `IAudioClient3::GetSharedModeEnginePeriod` for the mix format: `status` `ok` with `default_frames`, `fundamental_frames`, `min_frames`, `max_frames` and the same in ms (allowed low-latency periods are `min + k * fundamental <= max`); `not_supported` with `detail` (`IAudioClient3` cast gave `E_NOINTERFACE`, or driver `E_NOTIMPL`); or `error` with `code` (HRESULT) and `message`.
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
