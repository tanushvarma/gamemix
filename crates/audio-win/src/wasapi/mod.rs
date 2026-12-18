//! WASAPI device layer: endpoint enumeration, mix formats, engine/device periods, the Windows
//! build number, MMCSS registration and the QPC clock.
//!
//! This is the only module where `unsafe` is allowed; every block carries a `SAFETY` comment.
//! It only gathers facts; all judgement lives in the platform-neutral modules.
//!
//! Anti-cheat rules (plan R6, ADR-0001): this module never calls `CreateToolhelp32Snapshot` or
//! `OpenProcess`, never opens a handle to another process and installs no hooks. It only talks
//! to the audio endpoint API, `ntdll!RtlGetVersion` and MMCSS for its own threads. It never
//! initializes a stream, so `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM` is never set.
#![warn(clippy::undocumented_unsafe_blocks)]

use std::ffi::c_void;
use std::marker::PhantomData;
use std::sync::{mpsc, OnceLock};
use std::thread;
use std::time::Duration;

use windows::core::{w, Interface, PWSTR};
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{E_NOTIMPL, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, EDataFlow, IAudioClient,
    IAudioClient3, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE,
    DEVICE_STATEMASK_ALL, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::StructuredStorage::{
    PropVariantClear, PropVariantToStringAlloc, PROPVARIANT,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};

use crate::device::{vb_cable_role, DefaultRole, Direction, EndpointInfo, EndpointState};
use crate::format::{check_mix_format, MixFormat, RawExtensible, RawWaveFormat};
use crate::period::{
    DevicePeriod, DevicePeriodProbe, EnginePeriod, EnginePeriodProbe, OsFailure, PeriodReport,
};
use crate::report::{MmcssResult, OsInfo, OsVersion, SelftestInput};

/// How long the MMCSS scratch thread may take before it is reported as not answering.
pub const MMCSS_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Gather every fact the `--selftest` report needs.
pub fn gather_selftest_input() -> SelftestInput {
    let (version, version_error) = match os_version() {
        Ok(v) => (Some(v), None),
        Err(f) => (None, Some(f.message)),
    };
    let (endpoints, enumeration_error) = match list_endpoints() {
        Ok(endpoints) => (endpoints, None),
        Err(f) => (Vec::new(), Some(f.message)),
    };
    SelftestInput {
        os: OsInfo {
            platform: "windows".to_owned(),
            version,
            version_error,
        },
        enumeration_error,
        endpoints,
        mmcss: mmcss_probe(MMCSS_PROBE_TIMEOUT),
    }
}

/// Windows version via `RtlGetVersion` (not subject to the manifest-based lies of `GetVersionEx`).
pub fn os_version() -> Result<OsVersion, OsFailure> {
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a valid, writable OSVERSIONINFOW whose size field is set, as
    // RtlGetVersion requires; it writes only within that struct.
    let status = unsafe { RtlGetVersion(&mut info) };
    if status.0 >= 0 {
        Ok(OsVersion {
            major: info.dwMajorVersion,
            minor: info.dwMinorVersion,
            build: info.dwBuildNumber,
        })
    } else {
        Err(OsFailure {
            code: Some(status.0 as u32),
            message: format!("RtlGetVersion failed (NTSTATUS 0x{:08X})", status.0 as u32),
        })
    }
}

/// Every render and capture endpoint in every state, with mix format, format verdict and
/// periods for the active ones. Initializes COM (multithreaded) on the calling thread for the
/// duration of the call.
pub fn list_endpoints() -> Result<Vec<EndpointInfo>, OsFailure> {
    let _com = ComApartment::enter()?;
    // SAFETY: COM is initialized on this thread for the lifetime of `_com`, which outlives
    // every interface created below.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(failure)?;

    let mut endpoints = Vec::new();
    for (flow, direction) in [(eRender, Direction::Render), (eCapture, Direction::Capture)] {
        let defaults = default_ids(&enumerator, flow);
        // SAFETY: valid enumerator, valid flow and state mask constants.
        let collection =
            unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE(DEVICE_STATEMASK_ALL)) }
                .map_err(failure)?;
        // SAFETY: `collection` is a live IMMDeviceCollection.
        let count = unsafe { collection.GetCount() }.map_err(failure)?;
        for index in 0..count {
            // SAFETY: `index < count`, and the collection is alive.
            match unsafe { collection.Item(index) } {
                Ok(device) => endpoints.push(describe(&device, direction, &defaults)),
                Err(e) => endpoints.push(EndpointInfo {
                    id: String::new(),
                    name: format!("<endpoint #{index}>"),
                    direction,
                    state: EndpointState::Unknown,
                    default_roles: Vec::new(),
                    vb_cable: None,
                    mix_format: None,
                    format_check: None,
                    periods: None,
                    errors: vec![format!("IMMDeviceCollection::Item: {}", failure(e).message)],
                }),
            }
        }
    }
    Ok(endpoints)
}

/// Register a scratch thread with MMCSS "Pro Audio", then revert. Never blocks longer than
/// `timeout`.
pub fn mmcss_probe(timeout: Duration) -> MmcssResult {
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("mmcss-probe".to_owned())
        .spawn(move || {
            // The receiver may have timed out; nothing to report to then.
            let _ = tx.send(register_pro_audio_and_revert());
        });
    if let Err(e) = spawned {
        return MmcssResult::NotRun {
            reason: format!("could not start scratch thread: {e}"),
        };
    }
    rx.recv_timeout(timeout)
        .unwrap_or_else(|_| MmcssResult::NotRun {
            reason: format!(
                "scratch thread did not answer within {} s",
                timeout.as_secs()
            ),
        })
}

fn register_pro_audio_and_revert() -> MmcssResult {
    let mut task_index = 0u32;
    // SAFETY: the task name is a static NUL-terminated UTF-16 literal and `task_index` is a
    // valid out pointer for the duration of the call. Only the current thread is affected.
    match unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) } {
        Ok(handle) => {
            // SAFETY: `handle` was just returned for this thread and is reverted exactly once.
            let revert = unsafe { AvRevertMmThreadCharacteristics(handle) };
            MmcssResult::Registered {
                task_index,
                revert_error: revert.err().map(failure),
            }
        }
        Err(e) => MmcssResult::Failed(failure(e)),
    }
}

/// `QueryPerformanceCounter` in nanoseconds (the [`MonotonicClock`](crate::MonotonicClock)
/// timeline on Windows).
pub fn qpc_nanos() -> u64 {
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: valid out pointer. QPF cannot fail on Windows XP and later; on the
        // impossible failure `f` stays 0 and is handled below.
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        f
    });
    let mut counter = 0i64;
    // SAFETY: valid out pointer; QPC cannot fail on Windows XP and later.
    let _ = unsafe { QueryPerformanceCounter(&mut counter) };
    if frequency <= 0 || counter < 0 {
        return 0;
    }
    let nanos = u128::from(counter as u64) * 1_000_000_000 / u128::from(frequency as u64);
    u64::try_from(nanos).unwrap_or(u64::MAX)
}

fn describe(
    device: &IMMDevice,
    direction: Direction,
    defaults: &[(DefaultRole, String)],
) -> EndpointInfo {
    let mut errors = Vec::new();

    // SAFETY: `device` is a live IMMDevice; the returned string is freed by `take_pwstr`.
    let id = match unsafe { device.GetId() }.map_err(failure) {
        Ok(p) => take_pwstr(p).unwrap_or_else(|e| {
            errors.push(format!("GetId: {e}"));
            String::new()
        }),
        Err(f) => {
            errors.push(format!("GetId: {}", f.message));
            String::new()
        }
    };
    // SAFETY: `device` is a live IMMDevice.
    let state = match unsafe { device.GetState() } {
        Ok(s) => EndpointState::from_bits(s.0),
        Err(e) => {
            errors.push(format!("GetState: {}", failure(e).message));
            EndpointState::Unknown
        }
    };
    let name = friendly_name(device).unwrap_or_else(|e| {
        errors.push(format!("friendly name: {e}"));
        String::new()
    });

    let (mix_format, format_check, periods) = if state == EndpointState::Active {
        match probe_client(device) {
            Ok((mix, periods)) => (Some(mix), Some(check_mix_format(&mix)), Some(periods)),
            Err(e) => {
                errors.push(e);
                (None, None, None)
            }
        }
    } else {
        (None, None, None)
    };

    EndpointInfo {
        default_roles: defaults
            .iter()
            .filter(|(_, default_id)| !id.is_empty() && *default_id == id)
            .map(|(role, _)| *role)
            .collect(),
        vb_cable: vb_cable_role(&name, direction),
        id,
        name,
        direction,
        state,
        mix_format,
        format_check,
        periods,
        errors,
    }
}

fn default_ids(enumerator: &IMMDeviceEnumerator, flow: EDataFlow) -> Vec<(DefaultRole, String)> {
    [
        (eConsole, DefaultRole::Console),
        (eMultimedia, DefaultRole::Multimedia),
        (eCommunications, DefaultRole::Communications),
    ]
    .into_iter()
    .filter_map(|(erole, role)| {
        // SAFETY: valid enumerator and enum constants; a missing default is an Err, not UB.
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(flow, erole) }.ok()?;
        // SAFETY: `device` is a live IMMDevice; the string is freed by `take_pwstr`.
        let id = unsafe { device.GetId() }.ok()?;
        take_pwstr(id).ok().map(|id| (role, id))
    })
    .collect()
}

fn friendly_name(device: &IMMDevice) -> Result<String, String> {
    // SAFETY: `device` is a live IMMDevice; read-only access.
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.map_err(|e| failure(e).message)?;
    // SAFETY: `store` is live and the key is a valid static PROPERTYKEY.
    let value = PropVariant(
        unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.map_err(|e| failure(e).message)?,
    );
    // SAFETY: `value.0` is an initialized PROPVARIANT owned by the guard.
    let text = unsafe { PropVariantToStringAlloc(&value.0) }.map_err(|e| failure(e).message)?;
    take_pwstr(text)
}

/// Activate an `IAudioClient` (no stream is initialized) and read mix format and periods.
fn probe_client(device: &IMMDevice) -> Result<(MixFormat, PeriodReport), String> {
    // SAFETY: `device` is a live IMMDevice; activation parameters are optional and omitted.
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("Activate(IAudioClient): {}", failure(e).message))?;
    // SAFETY: `client` is live; the returned buffer is owned and freed by `CoTaskMem`.
    let format = CoTaskMem(
        unsafe { client.GetMixFormat() }
            .map_err(|e| format!("GetMixFormat: {}", failure(e).message))?,
    );
    if format.0.is_null() {
        return Err("GetMixFormat returned a null format".to_owned());
    }
    // SAFETY: GetMixFormat returns a valid WAVEFORMATEX followed by `cbSize` bytes, and the
    // buffer stays alive (owned by `format`) for this call.
    let raw = unsafe { read_wave_format(format.0) };

    let mut default_hns = 0i64;
    let mut minimum_hns = 0i64;
    // SAFETY: `client` is live and both out pointers are valid.
    let device_period =
        match unsafe { client.GetDevicePeriod(Some(&mut default_hns), Some(&mut minimum_hns)) } {
            Ok(()) => DevicePeriodProbe::Ok(DevicePeriod::from_hns(default_hns, minimum_hns)),
            Err(e) => DevicePeriodProbe::Error(failure(e)),
        };

    let engine_period = match client.cast::<IAudioClient3>() {
        Err(e) => EnginePeriodProbe::NotSupported {
            detail: format!("IAudioClient3 unavailable: {}", failure(e).message),
        },
        Ok(client3) => {
            let (mut default, mut fundamental, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
            // SAFETY: `client3` is live, `format.0` is the valid mix format from above and
            // all four out pointers are valid.
            let result = unsafe {
                client3.GetSharedModeEnginePeriod(
                    format.0,
                    &mut default,
                    &mut fundamental,
                    &mut min,
                    &mut max,
                )
            };
            match result {
                Ok(()) => EnginePeriodProbe::Ok(EnginePeriod::from_frames(
                    raw.samples_per_sec,
                    default,
                    fundamental,
                    min,
                    max,
                )),
                Err(e) if e.code() == E_NOTIMPL => EnginePeriodProbe::NotSupported {
                    detail: "driver returned E_NOTIMPL for GetSharedModeEnginePeriod".to_owned(),
                },
                Err(e) => EnginePeriodProbe::Error(failure(e)),
            }
        }
    };

    Ok((
        MixFormat::from_raw(raw),
        PeriodReport {
            device: device_period,
            engine: engine_period,
        },
    ))
}

/// Copy the fields gamemix needs out of an OS format structure.
///
/// # Safety
///
/// `ptr` must point to a readable `WAVEFORMATEX` followed by at least `cbSize` readable bytes.
unsafe fn read_wave_format(ptr: *const WAVEFORMATEX) -> RawWaveFormat {
    // SAFETY: guaranteed readable by the caller; the struct is packed, so read unaligned.
    let wfx = unsafe { ptr.read_unaligned() };
    let format_tag = wfx.wFormatTag;
    let cb_size = usize::from(wfx.cbSize);
    let tail = size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>();
    let extensible = if format_tag == crate::format::WAVE_FORMAT_EXTENSIBLE && cb_size >= tail {
        // SAFETY: `cbSize` covers the WAVEFORMATEXTENSIBLE tail, so the whole struct is
        // readable; packed, so read unaligned.
        let ext = unsafe { ptr.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned() };
        let samples = ext.Samples;
        let sub_format = ext.SubFormat;
        Some(RawExtensible {
            // SAFETY: every member of this union is a u16, so any bit pattern is valid.
            valid_bits_per_sample: unsafe { samples.wValidBitsPerSample },
            channel_mask: ext.dwChannelMask,
            sub_format: sub_format.to_u128(),
        })
    } else {
        None
    };
    RawWaveFormat {
        format_tag,
        channels: wfx.nChannels,
        samples_per_sec: wfx.nSamplesPerSec,
        bits_per_sample: wfx.wBitsPerSample,
        extensible,
    }
}

fn failure(e: windows::core::Error) -> OsFailure {
    let code = e.code().0 as u32;
    let text = e.message().to_string();
    OsFailure {
        code: Some(code),
        message: if text.trim().is_empty() {
            format!("HRESULT 0x{code:08X}")
        } else {
            format!("{} (0x{code:08X})", text.trim())
        },
    }
}

/// Convert and free a COM-allocated wide string.
fn take_pwstr(p: PWSTR) -> Result<String, String> {
    let owned = CoTaskMem(p.0);
    if owned.0.is_null() {
        return Err("null string".to_owned());
    }
    // SAFETY: non-null, NUL-terminated string allocated by COM and alive until `owned` drops.
    unsafe { p.to_string() }.map_err(|e| e.to_string())
}

/// Frees a `CoTaskMemAlloc` buffer on drop.
struct CoTaskMem<T>(*mut T);

impl<T> Drop for CoTaskMem<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from a COM API documented to allocate with
            // CoTaskMemAlloc, and is freed exactly once here.
            unsafe { CoTaskMemFree(Some(self.0.cast::<c_void>().cast_const())) };
        }
    }
}

/// Clears a `PROPVARIANT` on drop.
struct PropVariant(PROPVARIANT);

impl Drop for PropVariant {
    fn drop(&mut self) {
        // SAFETY: the PROPVARIANT was initialized by IPropertyStore::GetValue and is cleared
        // exactly once.
        let _ = unsafe { PropVariantClear(&mut self.0) };
    }
}

/// COM initialized on the current thread; uninitialized on drop if this guard initialized it.
struct ComApartment {
    owns: bool,
    /// COM initialization is per thread.
    _not_send: PhantomData<*const ()>,
}

impl ComApartment {
    fn enter() -> Result<Self, OsFailure> {
        // SAFETY: reserved pointer is None as required; balanced by CoUninitialize in Drop
        // when the call succeeded (S_OK or S_FALSE).
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                owns: true,
                _not_send: PhantomData,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Already initialized as STA by someone else; usable, but not ours to undo.
            Ok(Self {
                owns: false,
                _not_send: PhantomData,
            })
        } else {
            Err(failure(hr.into()))
        }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.owns {
            // SAFETY: balances the successful CoInitializeEx on this same thread (the guard
            // is !Send).
            unsafe { CoUninitialize() };
        }
    }
}
