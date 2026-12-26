//! WASAPI COM clients are created, drained and released on their owning MTA
//! thread. Notification callbacks only signal a state change.

use crate::control::{Controls, Mode, Options, Snapshot};
use crate::mixer;
use crate::pcm::{self, Encoding, Mix, ProcessPcm, Ring, Source};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::io::Write;
use std::mem::{ManuallyDrop, size_of};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::{
    Audio::*,
    KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE},
    Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT},
};
use windows::Win32::System::{
    Com::{
        BLOB, CLSCTX_ALL, CoCreateInstance, CoTaskMemAlloc, CoTaskMemFree, STGM_READ,
        StructuredStorage::{
            PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
            PropVariantToStringAlloc,
        },
    },
    Variant::VT_BLOB,
    WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
};
use windows::core::{HRESULT, HSTRING, Interface, PCWSTR, PWSTR, Ref, implement};

pub struct Apartment;

impl Apartment {
    pub fn init() -> Result<Self> {
        // SAFETY: this helper creates its own MTA and balances RoInitialize
        // exactly once on the same thread, after all COM objects are dropped.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)?; }
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize(); }
    }
}

pub fn enumerator() -> Result<IMMDeviceEnumerator> {
    Ok(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? })
}

pub fn default_device(devices: &IMMDeviceEnumerator) -> Result<IMMDevice> {
    Ok(unsafe { devices.GetDefaultAudioEndpoint(eRender, eMultimedia)? })
}

pub fn outputs(devices: &IMMDeviceEnumerator) -> Result<Vec<IMMDevice>> {
    let devices = unsafe { devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)? };
    let count = unsafe { devices.GetCount()? };
    Ok((0..count).filter_map(|index| unsafe { devices.Item(index) }.ok()).collect())
}

/// Only handles strings allocated with CoTaskMemAlloc by MMDevice/WASAPI.
pub unsafe fn owned_string(value: PWSTR) -> Result<String> {
    ensure!(!value.is_null(), "The audio endpoint returned no identifier.");
    let text = unsafe { value.to_string() };
    unsafe { CoTaskMemFree(Some(value.0.cast())); }
    Ok(text?)
}

pub fn device_id(device: &IMMDevice) -> Result<String> {
    unsafe { owned_string(device.GetId()?) }
}

pub fn friendly_name(device: &IMMDevice) -> Result<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ)? };
    let prop = unsafe { store.GetValue(&PKEY_Device_FriendlyName)? };
    unsafe { owned_string(PropVariantToStringAlloc(&prop)?) }
}

#[derive(Serialize)]
struct DeviceInfo {
    id: String,
    name: String,
    #[serde(rename = "isDefault")]
    is_default: bool,
}

pub fn print_devices() -> Result<()> {
    let _apartment = Apartment::init()?;
    let devices = enumerator()?;
    let main = default_device(&devices).and_then(|d| device_id(&d)).unwrap_or_default();
    let mut info = Vec::new();
    for device in outputs(&devices)? {
        let Ok(id) = device_id(&device) else { continue };
        let name = friendly_name(&device).unwrap_or_else(|_| id.clone());
        info.push(DeviceInfo { is_default: id == main, id, name });
    }
    println!("{}", serde_json::to_string(&info)?);
    Ok(())
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Complete(mpsc::SyncSender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Complete_Impl {
    fn ActivateCompleted(&self, _: Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        // Nothing apartment-bound crosses the callback. GetActivateResult
        // runs on the capture thread after the completion notification.
        let _ = self.0.try_send(());
        Ok(())
    }
}

fn activation_params(pid: u32) -> Result<PROPVARIANT> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid, ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // windows-rs drops the outer PROPVARIANT with PropVariantClear, even
    // though its inner union uses ManuallyDrop. A VT_BLOB must therefore
    // own an allocation compatible with CoTaskMemFree on every exit path.
    let size = size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>();
    let payload = unsafe { CoTaskMemAlloc(size) }.cast::<AUDIOCLIENT_ACTIVATION_PARAMS>();
    ensure!(!payload.is_null(), "Could not allocate process activation parameters.");
    // SAFETY: this is a fresh, suitably aligned allocation of exactly size.
    // Ownership transfers to the PROPVARIANT immediately after the write.
    unsafe { payload.write(params); }
    Ok(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size as u32,
                        pBlobData: payload.cast(),
                    },
                },
                ..Default::default()
            }),
        },
    })
}

fn process_client(pid: u32, stop: &Controls) -> Result<IAudioClient> {
    let activation = activation_params(pid)?;
    let (sender, receiver) = mpsc::sync_channel(1);
    let done: IActivateAudioInterfaceCompletionHandler = Complete(sender).into();
    let operation = unsafe {
        ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID,
            Some(&activation), &done)?
    };
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        if stop.read().stop { bail!("Capture cancelled."); }
        match receiver.recv_timeout(Duration::from_millis(40)) {
            Ok(()) => break,
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < until => continue,
            _ => bail!("Process loopback activation timed out."),
        }
    }
    let mut status = HRESULT(0);
    let mut interface = None;
    unsafe { operation.GetActivateResult(&mut status, &mut interface)?; }
    status.ok()?;
    Ok(interface.context("Process loopback returned no interface.")?.cast()?)
}

#[implement(IMMNotificationClient)]
struct Notify(Arc<AtomicBool>, bool);

impl Notify {
    fn topology(&self) -> windows::core::Result<()> {
        if self.1 { self.0.store(true, Ordering::Release); }
        Ok(())
    }
}

impl IMMNotificationClient_Impl for Notify_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> { self.topology() }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> { self.topology() }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> { self.topology() }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> { Ok(()) }
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> windows::core::Result<()> {
        if flow == eRender && role == eMultimedia { self.0.store(true, Ordering::Release); }
        Ok(())
    }
}

pub(super) struct DefaultWatcher {
    enumerator: IMMDeviceEnumerator,
    callback: IMMNotificationClient,
    changed: Arc<AtomicBool>,
}

impl DefaultWatcher {
    pub(super) fn new(enumerator: &IMMDeviceEnumerator, topology: bool) -> Result<Self> {
        let changed = Arc::new(AtomicBool::new(false));
        let callback: IMMNotificationClient = Notify(changed.clone(), topology).into();
        unsafe { enumerator.RegisterEndpointNotificationCallback(&callback)?; }
        Ok(Self { enumerator: enumerator.clone(), callback, changed })
    }

    pub(super) fn changed(&self) -> bool { self.changed.swap(false, Ordering::AcqRel) }
}

impl Drop for DefaultWatcher {
    fn drop(&mut self) {
        unsafe { let _ = self.enumerator.UnregisterEndpointNotificationCallback(&self.callback); }
    }
}

struct Format(*mut WAVEFORMATEX);

impl Drop for Format {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())); }
    }
}

impl Format {
    fn mix(&self) -> Result<(Mix, usize)> {
        ensure!(!self.0.is_null(), "Missing audio device format.");
        // SAFETY: GetMixFormat returns WAVEFORMATEX followed by cbSize extra
        // bytes. Read packed fields by value, never by aligned reference.
        let wave = unsafe { self.0.read_unaligned() };
        let mut mask = 0;
        let mut tag = u32::from(wave.wFormatTag);
        if tag == WAVE_FORMAT_EXTENSIBLE {
            ensure!(wave.cbSize as usize >= size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>(),
                "Truncated extensible audio format.");
            let extended = unsafe { self.0.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned() };
            let sub = extended.SubFormat;
            mask = extended.dwChannelMask;
            tag = if sub == KSDATAFORMAT_SUBTYPE_PCM { WAVE_FORMAT_PCM }
                else if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT { WAVE_FORMAT_IEEE_FLOAT }
                else { bail!("Unsupported audio subtype."); };
        }
        let encoding = match (tag, wave.wBitsPerSample) {
            (WAVE_FORMAT_PCM, 8) => Encoding::U8,
            (WAVE_FORMAT_PCM, 16) => Encoding::I16,
            (WAVE_FORMAT_PCM, 24) => Encoding::I24,
            (WAVE_FORMAT_PCM, 32) => Encoding::I32,
            (WAVE_FORMAT_IEEE_FLOAT, 32) => Encoding::Float,
            (WAVE_FORMAT_IEEE_FLOAT, 64) => Encoding::Double,
            _ => bail!("Unsupported audio encoding."),
        };
        let stride = wave.nBlockAlign as usize;
        let mix = Mix::new(encoding, wave.nChannels as usize, mask, wave.nSamplesPerSec as usize, stride)?;
        Ok((mix, stride))
    }
}

enum Converter {
    Device(Box<Mix>),
    Process(ProcessPcm),
}

struct Client {
    reader: IAudioCaptureClient,
    client: IAudioClient,
    converter: Converter,
    stride: usize,
}

impl Client {
    fn start(client: IAudioClient, converter: Converter, stride: usize) -> Result<Self> {
        let reader = unsafe { client.GetService::<IAudioCaptureClient>()? };
        unsafe { client.Start()?; }
        Ok(Self { reader, client, converter, stride })
    }

    fn from_process(pid: u32, controls: &Controls) -> Result<Self> {
        let client = process_client(pid, controls)?;
        let wave = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: pcm::RATE as u32,
            nAvgBytesPerSec: (pcm::RATE * 8) as u32,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &wave, None)?; }
        Self::start(client, Converter::Process(ProcessPcm::default()), 8)
    }

    fn from_device(device: &IMMDevice) -> Result<Self> {
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
        let format = Format(unsafe { client.GetMixFormat()? });
        let (mix, stride) = format.mix()?;
        unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
            1_000_000, 0, format.0, None)?; }
        Self::start(client, Converter::Device(Box::new(mix)), stride)
    }

    fn drain(&mut self, state: Snapshot, output: &mut Ring) -> Result<()> {
        // Bound each pass even if the driver keeps producing new packets.
        for _ in 0..64 {
            if unsafe { self.reader.GetNextPacketSize()? } == 0 { break; }
            let mut data = ptr::null_mut();
            let (mut frames, mut flags) = (0, 0);
            unsafe { self.reader.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?; }
            if frames == 0 { break; }
            if frames > 384_000 {
                unsafe { self.reader.ReleaseBuffer(frames)?; }
                bail!("Invalid audio packet size.");
            }
            let frame_count = frames as usize;
            let packet = if data.is_null() || flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                None
            } else {
                // SAFETY: WASAPI grants frames * nBlockAlign bytes until the
                // matching ReleaseBuffer below, on this same thread.
                Some(unsafe { std::slice::from_raw_parts(data, self.stride * frame_count) })
            };
            match &mut self.converter {
                Converter::Device(mix) => mix.convert(packet, frame_count, state.gain, output),
                Converter::Process(pcm) => pcm.convert(packet, frame_count, state, output),
            }
            unsafe { self.reader.ReleaseBuffer(frames)?; }
        }
        Ok(())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        unsafe { let _ = self.client.Stop(); }
    }
}

struct Loopback {
    client: Option<Client>,
    watcher: Option<DefaultWatcher>,
    retry: Instant,
    disconnected: Option<Instant>,
    period: Duration,
}

impl Loopback {
    fn detach(&mut self, output: &mut Ring) {
        self.client.take();
        output.clear();
        let now = Instant::now();
        self.retry = now + Duration::from_millis(250);
        self.disconnected.get_or_insert(now);
    }
}

impl Source for Loopback {
    fn period(&self) -> Duration { self.period }

    fn drain(&mut self, controls: Snapshot, output: &mut Ring) -> Result<()> {
        if self.watcher.as_ref().is_some_and(DefaultWatcher::changed) {
            self.detach(output);
        }
        if self.client.is_none() && Instant::now() >= self.retry
            && let Some(watcher) = &self.watcher
        {
            match default_device(&watcher.enumerator).and_then(|d| Client::from_device(&d)) {
                Ok(client) => { self.client = Some(client); self.disconnected = None; }
                Err(error) if self.disconnected.is_some_and(|at| at.elapsed() > Duration::from_secs(10)) => return Err(error),
                Err(_) => self.retry = Instant::now() + Duration::from_millis(250),
            }
        }
        if let Some(client) = &mut self.client
            && let Err(error) = client.drain(controls, output)
        {
            if self.watcher.is_none() { return Err(error); }
            self.detach(output);
        }
        Ok(())
    }
}

pub fn capture(options: Options, controls: Arc<Controls>, out: impl Write) -> Result<()> {
    let _apartment = Apartment::init()?;
    let mut watcher = None;
    let mut mixer = None;
    let (client, period) = match &options.mode {
        Mode::Process(pid) => {
            let client = match Client::from_process(*pid, &controls) {
                Ok(client) => client,
                Err(_) if controls.read().stop => return Ok(()),
                Err(error) => return Err(error.context("Process loopback failed")),
            };
            if options.local.is_some() && !controls.read().stop {
                mixer = Some(mixer::Worker::start(*pid, options.route_device.clone(), controls.clone())?);
            }
            (client, 10)
        }
        Mode::Default | Mode::Device(_) => {
            let devices = enumerator()?;
            let device = if let Mode::Device(id) = &options.mode {
                unsafe { devices.GetDevice(&HSTRING::from(id.as_str()))? }
            } else {
                watcher = Some(DefaultWatcher::new(&devices, false)?);
                default_device(&devices)?
            };
            (Client::from_device(&device)?, 20)
        }
        _ => bail!("Unexpected loopback mode."),
    };
    let source = Loopback { client: Some(client), watcher, period: Duration::from_millis(period),
        retry: Instant::now(), disconnected: None };
    let result = pcm::stream(source, &controls, out);
    drop(mixer);
    result
}

#[cfg(test)]
mod hosted {
    use super::*;

    #[test]
    fn activation_blob_is_owned_copied_and_dropped_without_opening_audio() -> Result<()> {
        for pid in 1..=64 {
            let original = activation_params(pid)?;
            let copy = original.clone();
            ensure!(original.vt() == VT_BLOB && copy.vt() == VT_BLOB, "Missing activation payload.");
            // SAFETY: the tags above discriminate the active union member.
            let original_data = unsafe { original.Anonymous.Anonymous.Anonymous.blob.pBlobData };
            let blob = unsafe { copy.Anonymous.Anonymous.Anonymous.blob };
            assert_ne!(blob.pBlobData, original_data);
            drop(original);
            ensure!(!blob.pBlobData.is_null() && blob.cbSize as usize == size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>(),
                "Unexpected size of the copied activation payload.");
            // SAFETY: PropVariantCopy owns a separate byte-for-byte payload.
            let params = unsafe { blob.pBlobData.cast::<AUDIOCLIENT_ACTIVATION_PARAMS>().read_unaligned() };
            assert_eq!(params.ActivationType, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK);
            let request = unsafe { params.Anonymous.ProcessLoopbackParams };
            assert_eq!(request.TargetProcessId, pid);
            assert_eq!(request.ProcessLoopbackMode, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE);
        }
        Ok(())
    }

    /// Dedicated nonpersistent render session. No endpoint volume, app
    /// route, default-device or AudioSrv configuration is ever changed.
    struct Tone {
        client: IAudioClient,
        writer: IAudioRenderClient,
        capacity: u32,
        index: usize,
    }

    impl Tone {
        fn start(output: &IMMDevice) -> Result<Self> {
            let client: IAudioClient = unsafe { output.Activate(CLSCTX_ALL, None)? };
            let wave = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 2,
                nSamplesPerSec: pcm::RATE as u32,
                nAvgBytesPerSec: (pcm::RATE * pcm::FRAME_BYTES) as u32,
                nBlockAlign: pcm::FRAME_BYTES as u16,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                | AUDCLNT_STREAMFLAGS_NOPERSIST;
            unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &wave, None)?; }
            let writer = unsafe { client.GetService::<IAudioRenderClient>()? };
            let capacity = unsafe { client.GetBufferSize()? };
            ensure!((1..=pcm::RATE as u32).contains(&capacity), "Unexpected WASAPI buffer size.");
            let mut session = Self { client, writer, capacity, index: 0 };
            session.fill()?;
            unsafe { session.client.Start()?; }
            Ok(session)
        }

        fn fill(&mut self) -> Result<()> {
            let queued = unsafe { self.client.GetCurrentPadding()? };
            let count = self.capacity.saturating_sub(queued);
            if count == 0 { return Ok(()); }
            let data = unsafe { self.writer.GetBuffer(count)? };
            ensure!(!data.is_null(), "Rendering a test signal requires writable frames.");
            // SAFETY: shared-mode GetBuffer acquired exactly count frames of
            // the stereo i16 client format until ReleaseBuffer below.
            let samples = unsafe { std::slice::from_raw_parts_mut(data, count as usize * pcm::FRAME_BYTES) };
            for frame in samples.chunks_exact_mut(pcm::FRAME_BYTES) {
                let phase = std::f64::consts::TAU * (self.index % 48) as f64 / 48.;
                let sample = ((phase.sin() * 2048.) as i16).to_le_bytes();
                frame[..2].copy_from_slice(&sample);
                frame[2..].copy_from_slice(&sample);
                self.index += 1;
            }
            unsafe { self.writer.ReleaseBuffer(count, 0)?; }
            Ok(())
        }
    }

    impl Drop for Tone {
        fn drop(&mut self) {
            unsafe { let _ = self.client.Stop(); }
        }
    }

    fn matches_tone(frames: &[u8]) -> bool {
        let (mut re, mut im, mut energy) = (0., 0., 0.);
        for (i, frame) in frames.chunks_exact(pcm::FRAME_BYTES).enumerate() {
            let amplitude = f64::from(i16::from_le_bytes([frame[0], frame[1]]));
            let phase = std::f64::consts::TAU * (i % 48) as f64 / 48.;
            re += amplitude * phase.cos();
            im += amplitude * phase.sin();
            energy += amplitude * amplitude;
        }
        let count = (frames.len() / pcm::FRAME_BYTES) as f64;
        energy > count * 16. && 2. * (re * re + im * im) > 0.6 * count * energy
    }

    fn hresult(error: &anyhow::Error) -> Option<u32> {
        error.downcast_ref::<windows::core::Error>().map(|e| e.code().0 as u32)
    }

    #[test]
    #[ignore = "explicitly enabled on a disposable GitHub-hosted Windows runner only"]
    fn self_process_loopback() -> Result<()> {
        ensure!(std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
            && std::env::var("RUNNER_OS").as_deref() == Ok("Windows")
            && std::env::var("VRCAST_AUDIO_CI").as_deref() == Ok("github-hosted"),
            "The native WASAPI diagnostic is limited to the hosted Windows fixture.");
        let _apartment = Apartment::init()?;
        let devices = enumerator()?;
        let available = match outputs(&devices) {
            Ok(outputs) => outputs,
            // No audio service is a valid limitation of a server runner.
            Err(error) if matches!(hresult(&error), Some(0x88890010 | 0x80070422 | 0x800706ba)) => {
                println!("WASAPI SKIP render_service_unavailable hr={:08x}", hresult(&error).unwrap());
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let pid = std::process::id();
        let controls = Controls::new(&Options::parse(&["--pid".into(), pid.to_string()])?);
        // Only this test process and its own render session are selected.
        // No entire-desktop capture and no eCapture endpoint is opened.
        let active = Client::from_process(pid, &controls);
        if available.is_empty() {
            match active {
                Ok(mut client) => {
                    let mut ring = Ring::new();
                    std::thread::sleep(Duration::from_millis(40));
                    client.drain(controls.read(), &mut ring)?;
                    println!("WASAPI activation=ok drain=ok render_count=0 SIGNAL SKIP no_render_endpoint");
                }
                Err(error) => println!("WASAPI SKIP no_render_endpoint activation_hr={:08x}",
                    hresult(&error).unwrap_or(0)),
            }
            return Ok(());
        }
        let mut client = active?;
        let output = default_device(&devices).unwrap_or_else(|_| available[0].clone());
        let mut tone = Tone::start(&output)?;
        let mut ring = Ring::new();
        let mut samples = [0u8; 4800 * pcm::FRAME_BYTES];
        let mut matched = 0;
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until && matched < 20 {
            std::thread::sleep(Duration::from_millis(8));
            tone.fill()?;
            client.drain(controls.read(), &mut ring)?;
            ring.read(&mut samples);
            matched += samples.chunks_exact(480 * pcm::FRAME_BYTES).filter(|s| matches_tone(s)).count();
        }
        println!("WASAPI self_pid_only render_count={} matched_10ms_blocks={matched}", available.len());
        ensure!(matched >= 20, "The synthetic 1 kHz reference did not reach process loopback.");
        Ok(())
    }
}
