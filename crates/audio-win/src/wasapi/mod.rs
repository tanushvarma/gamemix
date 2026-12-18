//! WASAPI device layer: endpoint enumeration, mix formats, engine/device periods, the Windows
//! build number, MMCSS registration and the QPC clock.
//!
//! This is the only module where `unsafe` is allowed; every block carries a `SAFETY` comment.
//! It only gathers facts; all judgement lives in the platform-neutral modules (format parsing
//! included: this side only hands over the raw `WAVEFORMATEX` bytes).
//!
//! Probing is minimally intrusive: render endpoints get an `IAudioClient` activated (no stream
//! initialized) for the mix format and periods; capture endpoints only have their property
//! store read (`PKEY_AudioEngine_DeviceFormat`), except VB-CABLE Output, which gamemix will
//! open and therefore probes like a render endpoint. No microphone is ever activated.
//!
//! Anti-cheat rules (plan R6, ADR-0001): this module never calls `CreateToolhelp32Snapshot` or
//! `OpenProcess`, never opens a handle to another process and installs no hooks. It only talks
//! to the audio endpoint API, `ntdll!RtlGetVersion` and MMCSS for its own threads. It never
//! initializes a stream, so `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM` is never set.
#![warn(clippy::undocumented_unsafe_blocks)]

use std::marker::PhantomData;
use std::sync::OnceLock;
use std::time::Duration;

use windows::core::{w, Interface, PWSTR};
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, EDataFlow, IAudioClient,
    IAudioClient3, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    PKEY_AudioEngine_DeviceFormat, DEVICE_STATE, DEVICE_STATEMASK_ALL, WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

use self::guards::{CoTaskMem, PropVariant};
use crate::device::{
    check_friendly_name, vb_cable_role, DefaultRole, Direction, EndpointInfo, EndpointState,
    FormatSource, VbCableRole,
};
use crate::format::{
    check_mix_format, parse_wave_format, wave_format_len, MixFormat, WAVEFORMATEX_SIZE,
};
use crate::period::{
    DevicePeriod, DevicePeriodProbe, EnginePeriod, EnginePeriodProbe, OsFailure, PeriodReport,
};
use crate::report::{EnumerationError, MmcssResult, OsInfo, OsVersion};
use crate::selftest::{run_with_timeout, DeviceFacts};

/// How long the MMCSS scratch thread may take before it is reported as not answering.
pub const MMCSS_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// OS facts for the report. Cheap and handle-free, so it runs outside the probe thread.
pub fn os_info() -> OsInfo {
    let (version, version_error) = match os_version() {
        Ok(v) => (Some(v), None),
        Err(f) => (None, Some(f.message)),
    };
    OsInfo {
        platform: "windows".to_owned(),
        version,
        version_error,
    }
}

/// Endpoint and MMCSS facts for the report (run on the selftest probe thread).
pub fn device_facts() -> DeviceFacts {
    let (endpoints, enumeration_errors) = list_endpoints();
    DeviceFacts {
        enumeration_errors,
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

/// Every render and capture endpoint in every state, with format, format verdict and (where
/// probed) periods for the active ones, plus per-flow enumeration failures: a failure listing
/// capture endpoints keeps the render endpoints already found. Initializes COM
/// (multithreaded) on the calling thread for the duration of the call.
pub fn list_endpoints() -> (Vec<EndpointInfo>, Vec<EnumerationError>) {
    let total_failure = |error| {
        (
            Vec::new(),
            vec![EnumerationError {
                direction: None,
                error,
            }],
        )
    };
    let _com = match ComApartment::enter() {
        Ok(com) => com,
        Err(f) => return total_failure(f),
    };
    // SAFETY: COM is initialized on this thread for the lifetime of `_com`, which is declared
    // first and so outlives every interface created below.
    let enumerator: IMMDeviceEnumerator =
        match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
            Ok(e) => e,
            Err(e) => return total_failure(failure(e)),
        };

    let mut endpoints = Vec::new();
    let mut errors = Vec::new();
    for (flow, direction) in [(eRender, Direction::Render), (eCapture, Direction::Capture)] {
        if let Err(error) = list_flow(&enumerator, flow, direction, &mut endpoints) {
            errors.push(EnumerationError {
                direction: Some(direction),
                error,
            });
        }
    }
    (endpoints, errors)
}

fn list_flow(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    direction: Direction,
    endpoints: &mut Vec<EndpointInfo>,
) -> Result<(), OsFailure> {
    let defaults = default_ids(enumerator, flow);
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
                format_source: None,
                format_check: None,
                periods: None,
                errors: vec![format!("IMMDeviceCollection::Item: {}", failure(e).message)],
            }),
        }
    }
    Ok(())
}

/// Register a scratch thread with MMCSS "Pro Audio", then revert. Never blocks longer than
/// `timeout`.
pub fn mmcss_probe(timeout: Duration) -> MmcssResult {
    run_with_timeout("mmcss-probe", timeout, register_pro_audio_and_revert)
        .unwrap_or_else(|f| MmcssResult::NotRun { reason: f.message })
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

    // SAFETY: `device` is a live IMMDevice; GetId hands over a CoTaskMem string, which
    // `take_pwstr` owns and frees.
    let id = match unsafe { device.GetId() }
        .map_err(|e| failure(e).message)
        .and_then(|p| unsafe { take_pwstr(p) })
    {
        Ok(id) => id,
        Err(e) => {
            errors.push(format!("GetId: {e}"));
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
    // SAFETY: `device` is a live IMMDevice; read-only access.
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }
        .map_err(|e| format!("OpenPropertyStore: {}", failure(e).message));
    let name = match store.as_ref().map_err(Clone::clone).and_then(friendly_name) {
        Ok(name) => {
            if let Err(e) = check_friendly_name(&name) {
                errors.push(e);
            }
            name
        }
        Err(e) => {
            errors.push(format!("friendly name: {e}"));
            String::new()
        }
    };
    let vb_cable = vb_cable_role(&name, direction);

    let (mut mix_format, mut format_source, mut periods) = (None, None, None);
    if state == EndpointState::Active {
        // Only endpoints gamemix may open get an audio client; other capture endpoints
        // (microphones) are read from the property store without activating anything.
        let activate = direction == Direction::Render || vb_cable == Some(VbCableRole::Output);
        let probed = if activate {
            probe_client(device).map(|(mix, p)| (mix, FormatSource::MixFormat, Some(p)))
        } else {
            store
                .as_ref()
                .map_err(Clone::clone)
                .and_then(device_format_property)
                .map(|mix| (mix, FormatSource::DeviceFormatProperty, None))
        };
        match probed {
            Ok((mix, source, p)) => {
                mix_format = Some(mix);
                format_source = Some(source);
                periods = p;
            }
            Err(e) => errors.push(e),
        }
    }

    EndpointInfo {
        default_roles: defaults
            .iter()
            .filter(|(_, default_id)| !id.is_empty() && *default_id == id)
            .map(|(role, _)| *role)
            .collect(),
        vb_cable,
        id,
        name,
        direction,
        state,
        format_check: mix_format.as_ref().map(check_mix_format),
        mix_format,
        format_source,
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
        // SAFETY: `device` is a live IMMDevice; GetId hands over a CoTaskMem string, which
        // `take_pwstr` owns and frees.
        let id = unsafe { device.GetId() }.ok()?;
        // SAFETY: `id` came straight from GetId and is not used again.
        unsafe { take_pwstr(id) }.ok().map(|id| (role, id))
    })
    .collect()
}

fn friendly_name(store: &IPropertyStore) -> Result<String, String> {
    // SAFETY: `store` is live and the key is a valid static PROPERTYKEY; GetValue returns an
    // initialized PROPVARIANT whose ownership passes to the guard.
    let value = unsafe {
        PropVariant::from_raw(
            store
                .GetValue(&PKEY_Device_FriendlyName)
                .map_err(|e| failure(e).message)?,
        )
    };
    // SAFETY: `value` holds an initialized PROPVARIANT for the duration of the call; the
    // result is a CoTaskMem string that `take_pwstr` owns and frees.
    unsafe {
        let text = PropVariantToStringAlloc(value.get()).map_err(|e| failure(e).message)?;
        take_pwstr(text)
    }
}

/// The shared-mode device format from `PKEY_AudioEngine_DeviceFormat` (a `VT_BLOB` holding a
/// `WAVEFORMATEX`), read without activating an audio client.
fn device_format_property(store: &IPropertyStore) -> Result<MixFormat, String> {
    let context = |e: String| format!("PKEY_AudioEngine_DeviceFormat: {e}");
    // SAFETY: `store` is live and the key is a valid static PROPERTYKEY; GetValue returns an
    // initialized PROPVARIANT whose ownership passes to the guard.
    let value = unsafe {
        PropVariant::from_raw(
            store
                .GetValue(&PKEY_AudioEngine_DeviceFormat)
                .map_err(|e| context(failure(e).message))?,
        )
    };
    let bytes = value
        .blob()
        .ok_or_else(|| context("missing or not a blob".to_owned()))?;
    parse_wave_format(bytes)
        .map(MixFormat::from_raw)
        .map_err(|e| context(e.to_string()))
}

/// Activate an `IAudioClient` (no stream is initialized) and read mix format and periods.
fn probe_client(device: &IMMDevice) -> Result<(MixFormat, PeriodReport), String> {
    // SAFETY: `device` is a live IMMDevice; activation parameters are optional and omitted.
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("Activate(IAudioClient): {}", failure(e).message))?;
    // SAFETY: `client` is live; GetMixFormat returns a CoTaskMemAlloc buffer whose ownership
    // passes to the guard.
    let format = unsafe {
        CoTaskMem::from_raw(
            client
                .GetMixFormat()
                .map_err(|e| format!("GetMixFormat: {}", failure(e).message))?,
        )
    };
    if format.as_ptr().is_null() {
        return Err("GetMixFormat returned a null format".to_owned());
    }
    // SAFETY: GetMixFormat returns a valid WAVEFORMATEX followed by `cbSize` bytes, and
    // `format` keeps the buffer alive while `bytes` is used (it is dropped at function end).
    let bytes = unsafe { wave_format_bytes(format.as_ptr()) };
    let raw = parse_wave_format(bytes).map_err(|e| format!("GetMixFormat: {e}"))?;

    let mut default_hns = 0i64;
    let mut minimum_hns = 0i64;
    // SAFETY: `client` is live and both out pointers are valid.
    let device_period =
        match unsafe { client.GetDevicePeriod(Some(&mut default_hns), Some(&mut minimum_hns)) } {
            Ok(()) => DevicePeriodProbe::Ok(DevicePeriod::from_hns(default_hns, minimum_hns)),
            Err(e) => DevicePeriodProbe::Error(failure(e)),
        };

    let engine_period = match client.cast::<IAudioClient3>() {
        Err(e) if e.code() == E_NOINTERFACE => EnginePeriodProbe::NotSupported {
            detail: "IAudioClient3 not implemented (E_NOINTERFACE)".to_owned(),
        },
        Err(e) => EnginePeriodProbe::Error(failure(e)),
        Ok(client3) => {
            let (mut default, mut fundamental, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
            // SAFETY: `client3` is live, `format` is the valid mix format from above and
            // all four out pointers are valid.
            let result = unsafe {
                client3.GetSharedModeEnginePeriod(
                    format.as_ptr(),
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

/// The bytes of an OS format structure: 18 for `WAVE_FORMAT_PCM`, otherwise `18 + cbSize`
/// (see [`wave_format_len`]). Parsing happens in [`parse_wave_format`].
///
/// # Safety
///
/// `ptr` must point to a readable `WAVEFORMATEX` followed by at least `cbSize` readable bytes
/// (unless its tag is `WAVE_FORMAT_PCM`), all of which stay alive and unmodified for `'a`.
unsafe fn wave_format_bytes<'a>(ptr: *const WAVEFORMATEX) -> &'a [u8] {
    // SAFETY: the caller guarantees the 18-byte header is readable for 'a; u8 has no
    // alignment requirement.
    let header = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), WAVEFORMATEX_SIZE) };
    let len = wave_format_len(header).unwrap_or(WAVEFORMATEX_SIZE);
    // SAFETY: the caller guarantees the header plus `cbSize` bytes (or just the header for
    // PCM, which is what `len` is) are readable for 'a.
    unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }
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
///
/// # Safety
///
/// `p` must be null or a NUL-terminated UTF-16 string allocated with `CoTaskMemAlloc` whose
/// ownership passes to this function (the caller must not use or free it afterwards).
unsafe fn take_pwstr(p: PWSTR) -> Result<String, String> {
    // SAFETY: ownership of the CoTaskMem allocation is handed over by the caller.
    let owned = unsafe { CoTaskMem::from_raw(p.0) };
    if owned.as_ptr().is_null() {
        return Err("null string".to_owned());
    }
    // SAFETY: non-null, NUL-terminated string allocated by COM and alive until `owned` drops.
    unsafe { p.to_string() }.map_err(|e| e.to_string())
}

/// Owning guards for OS allocations. Fields are private to this module, so a guard can only be
/// created through its `unsafe` constructor, whose contract makes the `Drop` sound.
mod guards {
    use std::ffi::c_void;

    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
    use windows::Win32::System::Variant::VT_BLOB;

    /// Frees a `CoTaskMemAlloc` buffer on drop.
    pub(super) struct CoTaskMem<T>(*mut T);

    impl<T> CoTaskMem<T> {
        /// Take ownership of a COM allocation.
        ///
        /// # Safety
        ///
        /// `ptr` must be null or allocated with `CoTaskMemAlloc`, and nothing else may free it.
        pub(super) unsafe fn from_raw(ptr: *mut T) -> Self {
            Self(ptr)
        }

        /// The owned pointer (null if the OS returned null).
        pub(super) fn as_ptr(&self) -> *mut T {
            self.0
        }
    }

    impl<T> Drop for CoTaskMem<T> {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `from_raw`'s contract: allocated with CoTaskMemAlloc and owned
                // solely by this guard, so it is freed exactly once here.
                unsafe { CoTaskMemFree(Some(self.0.cast::<c_void>().cast_const())) };
            }
        }
    }

    /// Clears a `PROPVARIANT` on drop.
    pub(super) struct PropVariant(PROPVARIANT);

    impl PropVariant {
        /// Take ownership of an initialized `PROPVARIANT`.
        ///
        /// # Safety
        ///
        /// `value` must be initialized (e.g. returned by `IPropertyStore::GetValue`) and owned
        /// by the caller, so clearing it once on drop is correct.
        pub(super) unsafe fn from_raw(value: PROPVARIANT) -> Self {
            Self(value)
        }

        /// The wrapped value.
        pub(super) fn get(&self) -> &PROPVARIANT {
            &self.0
        }

        /// The bytes of a `VT_BLOB` value; `None` for any other type or a null blob.
        pub(super) fn blob(&self) -> Option<&[u8]> {
            // SAFETY: `from_raw` guarantees an initialized PROPVARIANT, so the tagged
            // `Anonymous.Anonymous` view and its `vt` tag are valid to read.
            let tagged = unsafe { &self.0.Anonymous.Anonymous };
            if tagged.vt != VT_BLOB {
                return None;
            }
            // SAFETY: `vt == VT_BLOB`, so the `blob` member is the active one.
            let blob = unsafe { tagged.Anonymous.blob };
            if blob.pBlobData.is_null() {
                return None;
            }
            // SAFETY: a VT_BLOB owns `cbSize` bytes at `pBlobData`, freed only by
            // PropVariantClear in our Drop, so they live as long as `&self`.
            Some(unsafe { std::slice::from_raw_parts(blob.pBlobData, blob.cbSize as usize) })
        }
    }

    impl Drop for PropVariant {
        fn drop(&mut self) {
            // SAFETY: `from_raw`'s contract: initialized and solely owned, so it is cleared
            // exactly once here.
            let _ = unsafe { PropVariantClear(&mut self.0) };
        }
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

#[cfg(test)]
mod tests {
    use windows::Win32::Media::Audio::{WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0};

    use super::*;
    use crate::format::{
        SampleType, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, KSDATAFORMAT_SUBTYPE_PCM,
        WAVE_FORMAT_EXTENSIBLE, WAVE_FORMAT_PCM,
    };

    #[test]
    fn ksdataformat_constants_match_the_windows_crate() {
        assert_eq!(
            KSDATAFORMAT_SUBTYPE_PCM,
            windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM.to_u128()
        );
        assert_eq!(
            KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT.to_u128()
        );
    }

    #[test]
    fn parses_real_os_structures() {
        let ext = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 384_000,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 32,
            },
            dwChannelMask: 3,
            SubFormat: windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        };
        // SAFETY: `ext` is a complete WAVEFORMATEXTENSIBLE (cbSize 22) alive for the test.
        let bytes = unsafe { wave_format_bytes((&raw const ext).cast()) };
        assert_eq!(bytes.len(), 40);
        let mix = MixFormat::from_raw(parse_wave_format(bytes).unwrap());
        assert_eq!(mix.sample_type, SampleType::Float);
        assert_eq!(mix.channel_mask, Some(3));
        assert!(check_mix_format(&mix).accepted);

        let pcm = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM,
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 192_000,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // SAFETY: `pcm` is a complete WAVEFORMATEX alive for the test; PCM reads 18 bytes.
        let bytes = unsafe { wave_format_bytes(&raw const pcm) };
        let mix = MixFormat::from_raw(parse_wave_format(bytes).unwrap());
        assert_eq!(mix.sample_type, SampleType::Int);
        assert!(check_mix_format(&mix).accepted);
    }
}
