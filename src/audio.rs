use crate::filter::{HumDetector, HumFilterMode, MainsFrequency, NoiseFilter};
use crate::reverb::Freeverb;
use anyhow::{anyhow, Context, Result};
use coreaudio_sys as sys;
use log::{debug, error, info, warn};
use rtrb::{Consumer, Producer, RingBuffer};
use std::ffi::CStr;
use std::mem;
use std::os::raw::{c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const RING_BUFFER_CAPACITY_FRAMES: usize = 2048;
const MAX_FRAMES_PER_SLICE: u32 = 4096;
const MAX_CHANNELS: u32 = 32;
const RENDER_ERROR_THRESHOLD: u32 = 50;
const GAIN_RAMP_STEP: f32 = 1.0 / 64.0;

// 3-Tier Automatic Latency Lock parameters
const SILENCE_THRESHOLD: f32 = 0.004; // ~ -48 dBFS
const SILENCE_HOLD_SECONDS: f64 = 0.30; // 300 ms quiet before Tier 1 resync
const SILENCE_DRIFT_TRIGGER_FRAMES: usize = 8; // ~0.17 ms excess at 48 kHz
const SERVO_DEADBAND_FRAMES: f32 = 16.0; // +/-0.33 ms bit-exact 1.0x zone
const SERVO_KP: f64 = 0.00004;
const SERVO_MIN_RATE: f64 = 0.997; // -0.3% (~ -5 cents)
const SERVO_MAX_RATE: f64 = 1.003; // +0.3% (~ +5 cents)
const EMA_ALPHA: f32 = 0.02;
const CROSSFADE_MAX_FRAMES: usize = 64;
const SILENCE_CROSSFADE_FRAMES: usize = 32;

// (Input frames, Output frames)
pub const BUFFER_PRESETS: [(u32, u32); 7] = [
    (16, 64),
    (24, 96),
    (32, 128), // Default SoX Baseline: sox -V0 --multi-threaded --input-buffer 32 --buffer 128 -d -d
    (48, 128),
    (64, 128),
    (128, 256),
    (256, 512),
];
pub const DEFAULT_PRESET_INDEX: usize = 2; // (32 in / 128 out)

static HAL_RUNLOOP_ONCE: Once = Once::new();

/// Decouple CoreAudio HAL property notifications from the Main Thread CFRunLoop.
/// Must be called before any other CoreAudio calls to prevent AB-BA deadlocks with AppKit.
pub fn configure_coreaudio_background_runloop() {
    HAL_RUNLOOP_ONCE.call_once(|| {
        let addr = sys::AudioObjectPropertyAddress {
            mSelector: sys::kAudioHardwarePropertyRunLoop,
            mScope: sys::kAudioObjectPropertyScopeGlobal,
            mElement: sys::kAudioObjectPropertyElementMaster,
        };
        let null_runloop: sys::CFRunLoopRef = ptr::null_mut();
        unsafe {
            let status = sys::AudioObjectSetPropertyData(
                sys::kAudioObjectSystemObject,
                &addr,
                0,
                ptr::null(),
                mem::size_of::<sys::CFRunLoopRef>() as u32,
                &null_runloop as *const sys::CFRunLoopRef as *const c_void,
            );
            if status != 0 {
                warn!(
                    "Could not set kAudioHardwarePropertyRunLoop to NULL (OSStatus {})",
                    status
                );
            }
        }
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadphoneState {
    Connected(String),
    DisconnectedSpeakersDetected(String),
    NoMicrophone(String),
    NotFound,
}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)]
pub struct DeviceInfo {
    pub input_name: String,
    pub output_name: String,
    pub sample_rate: u32,
    pub headphone_state: HeadphoneState,
}

enum AudioCommand {
    SetBufferPreset(usize),
    RefreshDevices,
    Suspend,
    Resume,
    Shutdown,
}

pub type HeadphoneChangeCallback = Box<dyn Fn(&HeadphoneState) + Send + 'static>;
pub type MainsHzChangeCallback = Box<dyn Fn(MainsFrequency) + Send + 'static>;

struct ListenerNotifier {
    refresh_pending: Arc<AtomicBool>,
    tx: Arc<Mutex<Option<Sender<AudioCommand>>>>,
}

pub struct AudioEngine {
    tx: Arc<Mutex<Option<Sender<AudioCommand>>>>,
    shutdown_done: Arc<(Mutex<bool>, Condvar)>,
    control_thread: Mutex<Option<JoinHandle<()>>>,
    is_active: Arc<AtomicBool>,
    safety_lockout: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
    input_volume_bits: Arc<AtomicU32>, // f32 stored as u32 bits (0.0 to 1.5)
    reverb_wet_bits: Arc<AtomicU32>,   // f32 stored as u32 bits (0.0 to 1.0)
    hum_filter_mode: Arc<AtomicU8>,
    #[allow(dead_code)]
    detected_mains_hz: Arc<AtomicU8>,
    #[allow(dead_code)]
    refresh_pending: Arc<AtomicBool>,
}

impl AudioEngine {
    pub fn new(
        initial_preset_index: usize,
        initial_hum_filter: HumFilterMode,
        initial_mains_hz: MainsFrequency,
        on_headphone_change: HeadphoneChangeCallback,
        on_mains_hz_change: MainsHzChangeCallback,
    ) -> Result<Self> {
        configure_coreaudio_background_runloop();

        let is_active = Arc::new(AtomicBool::new(true));
        let safety_lockout = Arc::new(AtomicBool::new(true));
        let shutting_down = Arc::new(AtomicBool::new(false));
        let input_volume_bits = Arc::new(AtomicU32::new(0.75f32.to_bits()));
        let reverb_wet_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let hum_filter_mode = Arc::new(AtomicU8::new(initial_hum_filter as u8));
        let detected_mains_hz = Arc::new(AtomicU8::new(initial_mains_hz as u8));
        let refresh_pending = Arc::new(AtomicBool::new(false));

        let preset_idx = initial_preset_index.min(BUFFER_PRESETS.len() - 1);
        let (tx_raw, rx) = mpsc::channel::<AudioCommand>();
        let tx = Arc::new(Mutex::new(Some(tx_raw)));
        let shutdown_done = Arc::new((Mutex::new(false), Condvar::new()));

        let notifier = Arc::new(ListenerNotifier {
            refresh_pending: refresh_pending.clone(),
            tx: tx.clone(),
        });

        let mut worker = AudioWorker {
            input_unit: None,
            output_unit: None,
            active_input_id: None,
            active_output_id: None,
            active_sample_rate: 48_000.0,
            is_active: is_active.clone(),
            safety_lockout: safety_lockout.clone(),
            input_volume_bits: input_volume_bits.clone(),
            reverb_wet_bits: reverb_wet_bits.clone(),
            hum_filter_mode: hum_filter_mode.clone(),
            detected_mains_hz: detected_mains_hz.clone(),
            last_notified_mains_hz: initial_mains_hz,
            on_mains_hz_change,
            current_preset_index: preset_idx,
            last_notified_state: None,
            on_headphone_change,
            device_listeners: Vec::new(),
            notifier: notifier.clone(),
            suspended: false,
            consecutive_failures: 0,
            last_failure_at: None,
        };

        let shutdown_done_clone = shutdown_done.clone();
        let pending_clone = refresh_pending.clone();
        let shutting_down_clone = shutting_down.clone();

        let control_thread = thread::Builder::new()
            .name("MicMirror-AudioControl".to_string())
            .spawn(move || {
                // Ensure shutdown_done is always signaled on thread exit.
                struct ShutdownSignal(Arc<(Mutex<bool>, Condvar)>);
                impl Drop for ShutdownSignal {
                    fn drop(&mut self) {
                        let (lock, cvar) = &*self.0;
                        if let Ok(mut done) = lock.lock() {
                            *done = true;
                            cvar.notify_all();
                        }
                    }
                }
                let _signal = ShutdownSignal(shutdown_done_clone);

                let _system_listeners = SystemPropertyListenerGuard::register(notifier);

                // Initial async device discovery and stream setup (never blocks UI thread)
                worker.refresh_devices_safely();

                let poll_interval = Duration::from_secs(1);
                let watchdog_interval = Duration::from_secs(3);
                let mut last_watchdog = Instant::now();
                loop {
                    if shutting_down_clone.load(Ordering::Acquire) {
                        break;
                    }

                    let first_cmd = match rx.recv_timeout(poll_interval) {
                        Ok(cmd) => Some(cmd),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => break,
                    };

                    let was_timeout = first_cmd.is_none();
                    let mut do_shutdown = false;
                    let mut pending_preset: Option<usize> = None;
                    let mut do_refresh = false;
                    let mut sleep_transition: Option<bool> = None;

                    let mut next_cmd = first_cmd;
                    while let Some(cmd) = next_cmd {
                        match cmd {
                            AudioCommand::Shutdown => {
                                do_shutdown = true;
                                break;
                            }
                            AudioCommand::SetBufferPreset(idx) => {
                                pending_preset = Some(idx);
                            }
                            AudioCommand::RefreshDevices => {
                                do_refresh = true;
                            }
                            AudioCommand::Suspend => {
                                sleep_transition = Some(true);
                            }
                            AudioCommand::Resume => {
                                sleep_transition = Some(false);
                            }
                        }
                        next_cmd = rx.try_recv().ok();
                    }

                    if do_shutdown || shutting_down_clone.load(Ordering::Acquire) {
                        break;
                    }

                    if let Some(suspend) = sleep_transition {
                        if suspend {
                            info!("System going to sleep: stopping audio streams");
                            worker.suspended = true;
                            worker.stop_streams();
                        } else {
                            info!("System woke from sleep: refreshing audio devices");
                            worker.suspended = false;
                            worker.consecutive_failures = 0;
                            worker.last_failure_at = None;
                            do_refresh = true;
                        }
                    }

                    if do_refresh {
                        pending_clone.store(false, Ordering::SeqCst);
                        worker.refresh_devices_safely();
                        last_watchdog = Instant::now();
                    } else if was_timeout
                        && !worker.suspended
                        && last_watchdog.elapsed() >= watchdog_interval
                    {
                        // Watchdog tick: check if active devices died or render callbacks errored
                        worker.watchdog_check();
                        last_watchdog = Instant::now();
                    }

                    if !worker.suspended {
                        worker.sync_detected_mains_hz();
                    }

                    if let Some(idx) = pending_preset {
                        if !worker.suspended {
                            if let Err(e) = worker.set_buffer_preset(idx) {
                                error!("Failed to update CoreAudio buffer preset: {}", e);
                            }
                        } else {
                            worker.current_preset_index = idx.min(BUFFER_PRESETS.len() - 1);
                        }
                    }
                }

                worker.stop_streams();
            })
            .context("Failed to spawn AudioControl thread")?;

        Ok(Self {
            tx,
            shutdown_done,
            control_thread: Mutex::new(Some(control_thread)),
            is_active,
            safety_lockout,
            shutting_down,
            input_volume_bits,
            reverb_wet_bits,
            hum_filter_mode,
            detected_mains_hz,
            refresh_pending,
        })
    }

    pub fn set_buffer_preset(&self, preset_index: usize) {
        self.send_command(AudioCommand::SetBufferPreset(preset_index));
    }

    pub fn set_input_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.5)
        } else {
            0.0
        };
        self.input_volume_bits.store(clamped.to_bits(), Ordering::Relaxed);
    }

    #[allow(dead_code)]
    pub fn get_input_volume(&self) -> f32 {
        f32::from_bits(self.input_volume_bits.load(Ordering::Relaxed))
    }

    pub fn set_reverb_wet(&self, wet: f32) {
        let clamped = if wet.is_finite() {
            wet.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.reverb_wet_bits.store(clamped.to_bits(), Ordering::Relaxed);
    }

    #[allow(dead_code)]
    pub fn get_reverb_wet(&self) -> f32 {
        f32::from_bits(self.reverb_wet_bits.load(Ordering::Relaxed))
    }

    pub fn set_hum_filter_mode(&self, mode: HumFilterMode) {
        self.hum_filter_mode.store(mode as u8, Ordering::Relaxed);
    }

    pub fn set_active(&self, active: bool) {
        self.is_active.store(active, Ordering::SeqCst);
        info!("Sidetone active set to: {}", active);
    }

    #[allow(dead_code)]
    pub fn is_active(&self) -> bool {
        self.is_active.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn request_refresh_devices(&self) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if self
            .refresh_pending
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.send_command(AudioCommand::RefreshDevices);
        }
    }

    pub fn suspend(&self) {
        if !self.shutting_down.load(Ordering::Acquire) {
            self.send_command(AudioCommand::Suspend);
        }
    }

    pub fn resume(&self) {
        if !self.shutting_down.load(Ordering::Acquire) {
            self.send_command(AudioCommand::Resume);
        }
    }

    /// Initiate non-blocking shutdown. Safe to call from the Cocoa Main Thread.
    pub fn begin_shutdown(&self) {
        if self.shutting_down.swap(true, Ordering::SeqCst) {
            return;
        }
        info!("Initiating non-blocking AudioEngine shutdown...");
        self.is_active.store(false, Ordering::SeqCst);
        self.safety_lockout.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.tx.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(AudioCommand::Shutdown);
            }
        }
    }

    /// Wait up to `timeout` for the background audio control thread to finish tearing down.
    /// Returns `true` if teardown finished within `timeout`, `false` if timed out.
    pub fn wait_shutdown(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.shutdown_done;
        let finished = match lock.lock() {
            Ok(guard) => {
                match cvar.wait_timeout_while(guard, timeout, |done| !*done) {
                    Ok((g, _)) => *g,
                    Err(poisoned) => *poisoned.into_inner().0,
                }
            }
            Err(_) => false,
        };

        if finished {
            if let Ok(mut handle_guard) = self.control_thread.lock() {
                if let Some(handle) = handle_guard.take() {
                    let _ = handle.join();
                }
            }
            info!("AudioEngine streams stopped cleanly.");
        } else {
            warn!(
                "AudioEngine shutdown wait timed out after {:?}; exiting without blocking UI",
                timeout
            );
        }
        finished
    }

    fn send_command(&self, cmd: AudioCommand) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if let Ok(guard) = self.tx.lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(cmd);
            }
        }
    }
}

struct AudioWorker {
    input_unit: Option<HalInputUnit>,
    output_unit: Option<HalOutputUnit>,
    active_input_id: Option<sys::AudioDeviceID>,
    active_output_id: Option<sys::AudioDeviceID>,
    active_sample_rate: f64,
    is_active: Arc<AtomicBool>,
    safety_lockout: Arc<AtomicBool>,
    input_volume_bits: Arc<AtomicU32>,
    reverb_wet_bits: Arc<AtomicU32>,
    hum_filter_mode: Arc<AtomicU8>,
    detected_mains_hz: Arc<AtomicU8>,
    last_notified_mains_hz: MainsFrequency,
    on_mains_hz_change: MainsHzChangeCallback,
    current_preset_index: usize,
    last_notified_state: Option<HeadphoneState>,
    on_headphone_change: HeadphoneChangeCallback,
    device_listeners: Vec<DevicePropertyListenerGuard>,
    notifier: Arc<ListenerNotifier>,
    suspended: bool,
    consecutive_failures: u32,
    last_failure_at: Option<Instant>,
}

impl AudioWorker {
    fn sync_detected_mains_hz(&mut self) {
        let hz = MainsFrequency::from_u8(self.detected_mains_hz.load(Ordering::Acquire));
        if hz != self.last_notified_mains_hz {
            self.last_notified_mains_hz = hz;
            info!("Acoustic hum detector locked to {} Hz", hz as u8);
            (self.on_mains_hz_change)(hz);
        }
    }

    fn stop_streams(&mut self) {
        self.device_listeners.clear();
        // Stop input before output so producer stops pushing first
        self.input_unit = None;
        self.output_unit = None;
        self.active_input_id = None;
        self.active_output_id = None;
    }

    fn notify_state_if_changed(&mut self, new_state: HeadphoneState) {
        if self.last_notified_state.as_ref() != Some(&new_state) {
            self.last_notified_state = Some(new_state.clone());
            (self.on_headphone_change)(&new_state);
        }
    }

    fn init_streams(
        &mut self,
        input_id: sys::AudioDeviceID,
        input_name: &str,
        output_id: sys::AudioDeviceID,
        output_name: &str,
        in_frames: u32,
        out_frames: u32,
    ) -> Result<()> {
        self.stop_streams();

        let (producer, consumer) = RingBuffer::<[f32; 2]>::new(RING_BUFFER_CAPACITY_FRAMES);
        let output_started = Arc::new(AtomicBool::new(false));

        // Start output unit FIRST so consumer is ready before input pushes frames
        let output_unit = HalOutputUnit::start(
            output_id,
            in_frames,
            out_frames,
            consumer,
            self.is_active.clone(),
            self.safety_lockout.clone(),
            output_started.clone(),
        )?;

        let sample_rate = output_unit.sample_rate;

        let input_unit = match HalInputUnit::start(
            input_id,
            sample_rate,
            in_frames,
            producer,
            self.input_volume_bits.clone(),
            self.reverb_wet_bits.clone(),
            self.hum_filter_mode.clone(),
            self.detected_mains_hz.clone(),
            self.is_active.clone(),
            self.safety_lockout.clone(),
            output_started,
        ) {
            Ok(unit) => unit,
            Err(err) => {
                drop(output_unit);
                return Err(err);
            }
        };

        info!(
            "CoreAudio HAL units started: In='{}' (id={}, {}ch, {}f), Out='{}' (id={}, {}ch, {}f) @ {:.0}Hz",
            input_name,
            input_id,
            input_unit.channels,
            in_frames,
            output_name,
            output_id,
            output_unit.channels,
            out_frames,
            sample_rate
        );

        self.active_input_id = Some(input_id);
        self.active_output_id = Some(output_id);
        self.active_sample_rate = sample_rate;
        self.input_unit = Some(input_unit);
        self.output_unit = Some(output_unit);

        self.device_listeners =
            DevicePropertyListenerGuard::register_for_devices(&[input_id, output_id], &self.notifier);

        Ok(())
    }

    fn set_buffer_preset(&mut self, preset_index: usize) -> Result<()> {
        let idx = preset_index.min(BUFFER_PRESETS.len() - 1);
        if self.current_preset_index == idx && self.input_unit.is_some() && self.output_unit.is_some() {
            return Ok(());
        }

        self.current_preset_index = idx;
        let (in_f, out_f) = BUFFER_PRESETS[idx];
        info!("Setting buffer preset {}: In {}f / Out {}f", idx, in_f, out_f);

        self.stop_streams();

        if !self.safety_lockout.load(Ordering::SeqCst) {
            self.refresh_devices_safely();
        }

        Ok(())
    }

    fn watchdog_check(&mut self) {
        let mut needs_refresh = false;

        if let (Some(in_unit), Some(out_unit)) = (&self.input_unit, &self.output_unit) {
            let in_err = in_unit.error_count();
            let out_err = out_unit.error_count();
            if in_err >= RENDER_ERROR_THRESHOLD || out_err >= RENDER_ERROR_THRESHOLD {
                warn!(
                    "CoreAudio render error threshold reached (in={}, out={}); reinitializing",
                    in_err, out_err
                );
                needs_refresh = true;
            }
            let (resyncs, snaps, underruns) = out_unit.latency_stats();
            if resyncs > 0 || snaps > 0 || underruns > 0 {
                debug!(
                    "Latency lock stats: silence_resyncs={}, spike_snaps={}, underruns={}",
                    resyncs, snaps, underruns
                );
            }
        }

        if let Some(in_id) = self.active_input_id {
            if !is_device_alive(in_id) {
                warn!("Active input device {} is no longer alive", in_id);
                needs_refresh = true;
            }
        }
        if let Some(out_id) = self.active_output_id {
            if !is_device_alive(out_id) {
                warn!("Active output device {} is no longer alive", out_id);
                needs_refresh = true;
            }
        }

        if !needs_refresh && self.input_unit.is_none() {
            // If streams are down due to previous transient error, retry with backoff
            let backoff = Duration::from_secs(1u64 << self.consecutive_failures.min(4));
            let ready = self
                .last_failure_at
                .is_none_or(|t| t.elapsed() >= backoff);
            if ready {
                needs_refresh = true;
            }
        }

        if needs_refresh {
            self.refresh_devices_safely();
        }
    }

    fn refresh_devices_safely(&mut self) {
        if self.suspended {
            return;
        }

        let output_discovery = find_headphone_output_device();
        match output_discovery {
            OutputDiscovery::Headphones { id: out_id, name: out_name } => {
                match find_microphone_input_device() {
                    Some((in_id, in_name)) => {
                        self.safety_lockout.store(false, Ordering::SeqCst);

                        let current_rate = get_device_nominal_sample_rate(out_id).unwrap_or(48_000.0);
                        let devices_changed = self.active_input_id != Some(in_id)
                            || self.active_output_id != Some(out_id)
                            || (self.active_sample_rate - current_rate).abs() > 1.0
                            || self.input_unit.is_none()
                            || self.output_unit.is_none();

                        if devices_changed {
                            let (in_f, out_f) = BUFFER_PRESETS[self.current_preset_index];
                            match self.init_streams(in_id, &in_name, out_id, &out_name, in_f, out_f) {
                                Ok(()) => {
                                    self.consecutive_failures = 0;
                                    self.last_failure_at = None;
                                    self.notify_state_if_changed(HeadphoneState::Connected(out_name));
                                }
                                Err(e) => {
                                    error!("Failed to initialize CoreAudio streams: {}", e);
                                    self.stop_streams();
                                    self.safety_lockout.store(true, Ordering::SeqCst);
                                    self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                                    self.last_failure_at = Some(Instant::now());
                                    self.notify_state_if_changed(HeadphoneState::NotFound);
                                }
                            }
                        } else {
                            self.notify_state_if_changed(HeadphoneState::Connected(out_name));
                        }
                    }
                    None => {
                        warn!("Safety Lockout: Headphones '{}' detected, but no microphone found.", out_name);
                        self.safety_lockout.store(true, Ordering::SeqCst);
                        self.stop_streams();
                        self.notify_state_if_changed(HeadphoneState::NoMicrophone(out_name));
                    }
                }
            }
            OutputDiscovery::Speakers(speaker_name) => {
                self.safety_lockout.store(true, Ordering::SeqCst);
                self.stop_streams();
                self.consecutive_failures = 0;
                self.last_failure_at = None;
                self.notify_state_if_changed(HeadphoneState::DisconnectedSpeakersDetected(speaker_name));
            }
            OutputDiscovery::None => {
                self.safety_lockout.store(true, Ordering::SeqCst);
                self.stop_streams();
                self.consecutive_failures = 0;
                self.last_failure_at = None;
                self.notify_state_if_changed(HeadphoneState::NotFound);
            }
        }
    }
}

// ============================================================================
// CoreAudio Property Listeners (Lock-Free Notification Only)
// ============================================================================

unsafe extern "C" fn coreaudio_property_listener(
    _in_object_id: sys::AudioObjectID,
    _in_number_addresses: sys::UInt32,
    _in_addresses: *const sys::AudioObjectPropertyAddress,
    in_client_data: *mut c_void,
) -> sys::OSStatus {
    if in_client_data.is_null() {
        return 0;
    }
    let notifier = &*(in_client_data as *const ListenerNotifier);
    if notifier
        .refresh_pending
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        if let Ok(guard) = notifier.tx.try_lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(AudioCommand::RefreshDevices);
            }
        }
    }
    0
}

struct SystemPropertyListenerGuard {
    registered: Vec<sys::AudioObjectPropertyAddress>,
    client_data: *const ListenerNotifier,
}

impl SystemPropertyListenerGuard {
    fn register(notifier: Arc<ListenerNotifier>) -> Self {
        let selectors = [
            sys::kAudioHardwarePropertyDevices,
            sys::kAudioHardwarePropertyDefaultInputDevice,
            sys::kAudioHardwarePropertyDefaultOutputDevice,
        ];
        let client_data = Arc::into_raw(notifier);
        let mut registered = Vec::with_capacity(selectors.len());

        for selector in selectors {
            let addr = sys::AudioObjectPropertyAddress {
                mSelector: selector,
                mScope: sys::kAudioObjectPropertyScopeGlobal,
                mElement: sys::kAudioObjectPropertyElementMaster,
            };
            unsafe {
                let status = sys::AudioObjectAddPropertyListener(
                    sys::kAudioObjectSystemObject,
                    &addr,
                    Some(coreaudio_property_listener),
                    client_data as *mut c_void,
                );
                if status == 0 {
                    registered.push(addr);
                } else {
                    warn!(
                        "Failed to add system AudioObject listener 0x{:08x} (OSStatus {})",
                        selector, status
                    );
                }
            }
        }

        Self {
            registered,
            client_data,
        }
    }
}

impl Drop for SystemPropertyListenerGuard {
    fn drop(&mut self) {
        unsafe {
            for addr in &self.registered {
                let _ = sys::AudioObjectRemovePropertyListener(
                    sys::kAudioObjectSystemObject,
                    addr,
                    Some(coreaudio_property_listener),
                    self.client_data as *mut c_void,
                );
            }
            drop(Arc::from_raw(self.client_data));
        }
    }
}

struct DevicePropertyListenerGuard {
    device_id: sys::AudioDeviceID,
    registered: Vec<sys::AudioObjectPropertyAddress>,
    client_data: *const ListenerNotifier,
}

unsafe impl Send for DevicePropertyListenerGuard {}

impl DevicePropertyListenerGuard {
    fn register_for_devices(
        device_ids: &[sys::AudioDeviceID],
        notifier: &Arc<ListenerNotifier>,
    ) -> Vec<Self> {
        let selectors = [
            sys::kAudioDevicePropertyDeviceIsAlive,
            sys::kAudioDevicePropertyNominalSampleRate,
            sys::kAudioDevicePropertyDataSource,
        ];

        let mut guards = Vec::new();
        for &device_id in device_ids {
            if guards.iter().any(|g: &DevicePropertyListenerGuard| g.device_id == device_id) {
                continue;
            }
            let client_data = Arc::into_raw(notifier.clone());
            let mut registered = Vec::with_capacity(selectors.len());
            for selector in selectors {
                let addr = sys::AudioObjectPropertyAddress {
                    mSelector: selector,
                    mScope: sys::kAudioObjectPropertyScopeGlobal,
                    mElement: sys::kAudioObjectPropertyElementMaster,
                };
                unsafe {
                    let status = sys::AudioObjectAddPropertyListener(
                        device_id,
                        &addr,
                        Some(coreaudio_property_listener),
                        client_data as *mut c_void,
                    );
                    if status == 0 {
                        registered.push(addr);
                    }
                }
            }
            guards.push(Self {
                device_id,
                registered,
                client_data,
            });
        }
        guards
    }
}

impl Drop for DevicePropertyListenerGuard {
    fn drop(&mut self) {
        unsafe {
            for addr in &self.registered {
                let _ = sys::AudioObjectRemovePropertyListener(
                    self.device_id,
                    addr,
                    Some(coreaudio_property_listener),
                    self.client_data as *mut c_void,
                );
            }
            drop(Arc::from_raw(self.client_data));
        }
    }
}

// ============================================================================
// Lock-Free, Hardened CoreAudio AUHAL Units
// ============================================================================

struct RawAudioUnit(sys::AudioUnit);

impl RawAudioUnit {
    fn create() -> Result<Self> {
        let desc = sys::AudioComponentDescription {
            componentType: sys::kAudioUnitType_Output,
            componentSubType: sys::kAudioUnitSubType_HALOutput,
            componentManufacturer: sys::kAudioUnitManufacturer_Apple,
            componentFlags: 0,
            componentFlagsMask: 0,
        };

        unsafe {
            let comp = sys::AudioComponentFindNext(ptr::null_mut(), &desc);
            if comp.is_null() {
                return Err(anyhow!("Failed to find Apple HALOutput AudioComponent"));
            }
            let mut unit: sys::AudioUnit = ptr::null_mut();
            check_os_status(
                sys::AudioComponentInstanceNew(comp, &mut unit),
                "AudioComponentInstanceNew",
            )?;
            if unit.is_null() {
                return Err(anyhow!("AudioComponentInstanceNew returned null AudioUnit"));
            }
            Ok(Self(unit))
        }
    }

    fn as_raw(&self) -> sys::AudioUnit {
        self.0
    }

    fn into_raw(self) -> sys::AudioUnit {
        let raw = self.0;
        mem::forget(self);
        raw
    }
}

impl Drop for RawAudioUnit {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                sys::AudioComponentInstanceDispose(self.0);
            }
        }
    }
}

struct InputCallbackState {
    unit: sys::AudioUnit,
    channels: usize,
    scratch: Vec<f32>,
    producer: Producer<[f32; 2]>,
    volume_bits: Arc<AtomicU32>,
    reverb_wet_bits: Arc<AtomicU32>,
    hum_filter_mode: Arc<AtomicU8>,
    detected_mains_hz: Arc<AtomicU8>,
    is_active: Arc<AtomicBool>,
    safety_lockout: Arc<AtomicBool>,
    output_started: Arc<AtomicBool>,
    stopping: AtomicBool,
    error_count: AtomicU32,
    was_active: bool,
    noise_filter: NoiseFilter,
    hum_detector: HumDetector,
    reverb: Freeverb,
}

struct HalInputUnit {
    unit: sys::AudioUnit,
    state_ptr: *mut InputCallbackState,
    channels: u32,
}

unsafe impl Send for HalInputUnit {}

impl HalInputUnit {
    #[allow(clippy::too_many_arguments)]
    fn start(
        device_id: sys::AudioDeviceID,
        target_sample_rate: f64,
        buffer_frames: u32,
        producer: Producer<[f32; 2]>,
        volume_bits: Arc<AtomicU32>,
        reverb_wet_bits: Arc<AtomicU32>,
        hum_filter_mode: Arc<AtomicU8>,
        detected_mains_hz: Arc<AtomicU8>,
        is_active: Arc<AtomicBool>,
        safety_lockout: Arc<AtomicBool>,
        output_started: Arc<AtomicBool>,
    ) -> Result<Self> {
        let raw_unit = RawAudioUnit::create()?;
        let unit = raw_unit.as_raw();

        unsafe {
            let enable_io: u32 = 1;
            let disable_io: u32 = 0;
            check_os_status(
                sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioOutputUnitProperty_EnableIO,
                    sys::kAudioUnitScope_Input,
                    1,
                    &enable_io as *const u32 as *const c_void,
                    mem::size_of::<u32>() as u32,
                ),
                "EnableIO(Input)",
            )?;
            check_os_status(
                sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioOutputUnitProperty_EnableIO,
                    sys::kAudioUnitScope_Output,
                    0,
                    &disable_io as *const u32 as *const c_void,
                    mem::size_of::<u32>() as u32,
                ),
                "EnableIO(Output=0)",
            )?;
            check_os_status(
                sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioOutputUnitProperty_CurrentDevice,
                    sys::kAudioUnitScope_Global,
                    0,
                    &device_id as *const sys::AudioDeviceID as *const c_void,
                    mem::size_of::<sys::AudioDeviceID>() as u32,
                ),
                "CurrentDevice(Input)",
            )?;

            set_device_buffer_frame_size(
                device_id,
                sys::kAudioObjectPropertyScopeInput,
                buffer_frames,
            );

            // Query hardware input stream format so channel count matches physical device
            let mut hw_asbd = sys::AudioStreamBasicDescription::default();
            let mut asbd_size = mem::size_of::<sys::AudioStreamBasicDescription>() as u32;
            let channels = if sys::AudioUnitGetProperty(
                unit,
                sys::kAudioUnitProperty_StreamFormat,
                sys::kAudioUnitScope_Input,
                1,
                &mut hw_asbd as *mut _ as *mut c_void,
                &mut asbd_size,
            ) == 0
                && hw_asbd.mChannelsPerFrame > 0
            {
                hw_asbd.mChannelsPerFrame.clamp(1, MAX_CHANNELS)
            } else {
                device_channel_count(device_id, sys::kAudioObjectPropertyScopeInput)
                    .clamp(1, MAX_CHANNELS)
            };

            let asbd = make_f32_interleaved_asbd(target_sample_rate, channels);
            check_os_status(
                sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioUnitProperty_StreamFormat,
                    sys::kAudioUnitScope_Output,
                    1,
                    &asbd as *const sys::AudioStreamBasicDescription as *const c_void,
                    mem::size_of::<sys::AudioStreamBasicDescription>() as u32,
                ),
                "StreamFormat(Input)",
            )?;

            let max_frames = MAX_FRAMES_PER_SLICE;
            check_os_status(
                sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioUnitProperty_MaximumFramesPerSlice,
                    sys::kAudioUnitScope_Global,
                    0,
                    &max_frames as *const u32 as *const c_void,
                    mem::size_of::<u32>() as u32,
                ),
                "MaximumFramesPerSlice(Input)",
            )?;

            let initial_mode = HumFilterMode::from_u8(hum_filter_mode.load(Ordering::Relaxed));
            let initial_hz = MainsFrequency::from_u8(detected_mains_hz.load(Ordering::Relaxed));
            let state = Box::new(InputCallbackState {
                unit,
                channels: channels as usize,
                scratch: vec![0.0f32; (MAX_FRAMES_PER_SLICE as usize) * (channels as usize)],
                producer,
                volume_bits,
                reverb_wet_bits,
                hum_filter_mode,
                detected_mains_hz,
                is_active,
                safety_lockout,
                output_started,
                stopping: AtomicBool::new(false),
                error_count: AtomicU32::new(0),
                was_active: false,
                noise_filter: NoiseFilter::new(target_sample_rate, initial_mode, initial_hz),
                hum_detector: HumDetector::new(target_sample_rate),
                reverb: Freeverb::new(target_sample_rate),
            });
            let state_ptr = Box::into_raw(state);

            let cb = sys::AURenderCallbackStruct {
                inputProc: Some(input_render_callback),
                inputProcRefCon: state_ptr as *mut c_void,
            };
            if let Err(e) = check_os_status(
                sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioOutputUnitProperty_SetInputCallback,
                    sys::kAudioUnitScope_Global,
                    0,
                    &cb as *const sys::AURenderCallbackStruct as *const c_void,
                    mem::size_of::<sys::AURenderCallbackStruct>() as u32,
                ),
                "SetInputCallback",
            ) {
                drop(raw_unit);
                drop(Box::from_raw(state_ptr));
                return Err(e);
            }

            if let Err(e) =
                check_os_status(sys::AudioUnitInitialize(unit), "AudioUnitInitialize(Input)")
            {
                let empty_cb = sys::AURenderCallbackStruct {
                    inputProc: None,
                    inputProcRefCon: ptr::null_mut(),
                };
                let _ = sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioOutputUnitProperty_SetInputCallback,
                    sys::kAudioUnitScope_Global,
                    0,
                    &empty_cb as *const _ as *const c_void,
                    mem::size_of::<sys::AURenderCallbackStruct>() as u32,
                );
                drop(raw_unit);
                drop(Box::from_raw(state_ptr));
                return Err(e);
            }

            if let Err(e) =
                check_os_status(sys::AudioOutputUnitStart(unit), "AudioOutputUnitStart(Input)")
            {
                let _ = sys::AudioOutputUnitStop(unit);
                let empty_cb = sys::AURenderCallbackStruct {
                    inputProc: None,
                    inputProcRefCon: ptr::null_mut(),
                };
                let _ = sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioOutputUnitProperty_SetInputCallback,
                    sys::kAudioUnitScope_Global,
                    0,
                    &empty_cb as *const _ as *const c_void,
                    mem::size_of::<sys::AURenderCallbackStruct>() as u32,
                );
                let _ = sys::AudioUnitUninitialize(unit);
                drop(raw_unit);
                drop(Box::from_raw(state_ptr));
                return Err(e);
            }

            Ok(Self {
                unit: raw_unit.into_raw(),
                state_ptr,
                channels,
            })
        }
    }

    fn error_count(&self) -> u32 {
        unsafe { (*self.state_ptr).error_count.load(Ordering::Relaxed) }
    }
}

impl Drop for HalInputUnit {
    fn drop(&mut self) {
        unsafe {
            // Strict 6-step teardown: signal stopping -> stop -> clear callback -> uninit -> dispose -> free state
            (*self.state_ptr).stopping.store(true, Ordering::Release);
            let _ = sys::AudioOutputUnitStop(self.unit);
            let empty_cb = sys::AURenderCallbackStruct {
                inputProc: None,
                inputProcRefCon: ptr::null_mut(),
            };
            let _ = sys::AudioUnitSetProperty(
                self.unit,
                sys::kAudioOutputUnitProperty_SetInputCallback,
                sys::kAudioUnitScope_Global,
                0,
                &empty_cb as *const _ as *const c_void,
                mem::size_of::<sys::AURenderCallbackStruct>() as u32,
            );
            let _ = sys::AudioUnitUninitialize(self.unit);
            let _ = sys::AudioComponentInstanceDispose(self.unit);
            drop(Box::from_raw(self.state_ptr));
        }
    }
}

unsafe extern "C" fn input_render_callback(
    in_ref_con: *mut c_void,
    io_action_flags: *mut sys::AudioUnitRenderActionFlags,
    in_time_stamp: *const sys::AudioTimeStamp,
    in_bus_number: sys::UInt32,
    in_number_frames: sys::UInt32,
    _io_data: *mut sys::AudioBufferList,
) -> sys::OSStatus {
    if in_ref_con.is_null() {
        return 0;
    }
    let state = &mut *(in_ref_con as *mut InputCallbackState);
    if state.stopping.load(Ordering::Acquire) {
        return 0;
    }
    if in_number_frames == 0 || in_number_frames > MAX_FRAMES_PER_SLICE || state.channels == 0 {
        return 0;
    }

    let active = state.is_active.load(Ordering::Relaxed)
        && !state.safety_lockout.load(Ordering::Relaxed);
    if !active {
        if state.was_active {
            state.noise_filter.reset();
            state.reverb.reset();
            state.was_active = false;
        }
        return 0;
    }
    if !state.output_started.load(Ordering::Acquire) {
        return 0;
    }
    state.was_active = true;

    let sample_count = (in_number_frames as usize) * state.channels;
    if sample_count > state.scratch.len() {
        return 0;
    }
    let byte_size = (sample_count * mem::size_of::<f32>()) as u32;

    let mut buffer_list = sys::AudioBufferList {
        mNumberBuffers: 1,
        mBuffers: [sys::AudioBuffer {
            mNumberChannels: state.channels as u32,
            mDataByteSize: byte_size,
            mData: state.scratch.as_mut_ptr() as *mut c_void,
        }],
    };

    let status = sys::AudioUnitRender(
        state.unit,
        io_action_flags,
        in_time_stamp,
        in_bus_number,
        in_number_frames,
        &mut buffer_list,
    );
    if status != 0 {
        state.error_count.fetch_add(1, Ordering::Relaxed);
        return status;
    }
    state.error_count.store(0, Ordering::Relaxed);

    let actual_samples = (buffer_list.mBuffers[0].mDataByteSize as usize / mem::size_of::<f32>())
        .min(sample_count);

    let raw_vol = f32::from_bits(state.volume_bits.load(Ordering::Relaxed));
    let volume = if raw_vol.is_finite() {
        raw_vol.clamp(0.0, 1.5)
    } else {
        0.0
    };
    let wet = f32::from_bits(state.reverb_wet_bits.load(Ordering::Relaxed));
    state.reverb.set_reverb_amount(wet);

    let mode = HumFilterMode::from_u8(state.hum_filter_mode.load(Ordering::Relaxed));
    let auto_hz = MainsFrequency::from_u8(state.detected_mains_hz.load(Ordering::Relaxed));
    state.noise_filter.set_config(mode, auto_hz);

    let data = &state.scratch[..actual_samples];
    let channels = state.channels;

    for chunk in data.chunks_exact(channels) {
        let raw_mono: f32 = if channels == 1 {
            chunk[0]
        } else if channels == 2 {
            (chunk[0] + chunk[1]) * 0.5
        } else {
            chunk.iter().sum::<f32>() / (channels as f32)
        };

        let clean_mono = if raw_mono.is_finite() { raw_mono } else { 0.0 };
        if mode == HumFilterMode::HumAuto {
            if let Some(locked_hz) = state.hum_detector.push_sample(clean_mono) {
                state.detected_mains_hz.store(locked_hz as u8, Ordering::Release);
                state.noise_filter.set_config(mode, locked_hz);
            }
        }
        let filtered_mono = state.noise_filter.process(clean_mono);
        let scaled_sample = filtered_mono * volume;
        let (out_l, out_r) = state.reverb.process(scaled_sample);

        let _ = state.producer.push([out_l, out_r]);
    }

    0
}

/// Lock-free, zero-allocation 3-Tier Automatic Latency Lock:
/// - Tier 1: Silence-gated instant resync (when mic + reverb stay < -48 dBFS for >= 300 ms)
/// - Tier 2: Continuous micro-drift PI linear resampler (bit-exact 1.0x inside deadband)
/// - Tier 3: Crossfaded emergency spike snap (prevents runaway queue without starving req_frames)
struct LatencyController {
    target_post_pop: usize,
    max_post_pop: usize,
    silence_hold_frames: usize,
    quiet_frames: usize,
    ema_post_pop: f32,
    ema_initialized: bool,
    playback_rate: f64,
    frac_pos: f64,
    prev_frame: [f32; 2],
    curr_frame: [f32; 2],
    has_curr: bool,
    xfade_old: [[f32; 2]; CROSSFADE_MAX_FRAMES],
    xfade_len: usize,
    xfade_idx: usize,
    silence_resyncs: u32,
    spike_snaps: u32,
    underruns: u32,
}

impl LatencyController {
    fn new(target_in_frames: usize, sample_rate: f64) -> Self {
        let valid_rate = if sample_rate.is_finite() {
            sample_rate.clamp(8_000.0, 384_000.0)
        } else {
            48_000.0
        };
        let target_post_pop = target_in_frames.clamp(16, 48);
        let max_post_pop = (target_in_frames * 2 + 192).min(RING_BUFFER_CAPACITY_FRAMES / 2);
        let silence_hold_frames = ((valid_rate * SILENCE_HOLD_SECONDS).round() as usize).max(64);

        Self {
            target_post_pop,
            max_post_pop,
            silence_hold_frames,
            quiet_frames: 0,
            ema_post_pop: target_post_pop as f32,
            ema_initialized: false,
            playback_rate: 1.0,
            frac_pos: 0.0,
            prev_frame: [0.0, 0.0],
            curr_frame: [0.0, 0.0],
            has_curr: false,
            xfade_old: [[0.0, 0.0]; CROSSFADE_MAX_FRAMES],
            xfade_len: 0,
            xfade_idx: 0,
            silence_resyncs: 0,
            spike_snaps: 0,
            underruns: 0,
        }
    }

    fn reset(&mut self) {
        self.quiet_frames = 0;
        self.ema_post_pop = self.target_post_pop as f32;
        self.ema_initialized = false;
        self.playback_rate = 1.0;
        self.frac_pos = 0.0;
        self.prev_frame = [0.0, 0.0];
        self.curr_frame = [0.0, 0.0];
        self.has_curr = false;
        self.xfade_len = 0;
        self.xfade_idx = 0;
    }

    fn trim_with_crossfade(
        &mut self,
        consumer: &mut Consumer<[f32; 2]>,
        excess: usize,
        max_xfade: usize,
    ) {
        let xfade_len = max_xfade.min(excess).min(CROSSFADE_MAX_FRAMES);
        for slot in &mut self.xfade_old[..xfade_len] {
            *slot = consumer.pop().unwrap_or([0.0, 0.0]);
        }
        let skip = excess.saturating_sub(xfade_len);
        if skip > 0 {
            let avail = consumer.slots().min(skip);
            if avail > 0 {
                if let Ok(chunk) = consumer.read_chunk(avail) {
                    chunk.commit_all();
                }
            }
        }
        self.xfade_len = xfade_len;
        self.xfade_idx = 0;
        self.has_curr = false;
        self.frac_pos = 0.0;
        self.playback_rate = 1.0;
        self.ema_post_pop = self.target_post_pop as f32;
        self.ema_initialized = true;
    }

    fn begin_block(&mut self, consumer: &mut Consumer<[f32; 2]>, req_frames: usize) {
        let slots = consumer.slots();
        let post_pop_slots = slots.saturating_sub(req_frames);

        if !self.ema_initialized {
            self.ema_post_pop = post_pop_slots as f32;
            self.ema_initialized = true;
        } else {
            self.ema_post_pop += EMA_ALPHA * ((post_pop_slots as f32) - self.ema_post_pop);
        }

        // Tier 3: Crossfaded emergency spike snap (leaves >= req_frames + target_post_pop)
        if post_pop_slots > self.max_post_pop {
            let excess = post_pop_slots - self.target_post_pop;
            self.trim_with_crossfade(consumer, excess, CROSSFADE_MAX_FRAMES);
            self.spike_snaps = self.spike_snaps.saturating_add(1);
            return;
        }

        // Tier 1: Silence-gated instant resync (100% inaudible pause trim)
        if self.quiet_frames >= self.silence_hold_frames
            && post_pop_slots > self.target_post_pop + SILENCE_DRIFT_TRIGGER_FRAMES
        {
            let excess = post_pop_slots - self.target_post_pop;
            self.trim_with_crossfade(consumer, excess, SILENCE_CROSSFADE_FRAMES);
            self.silence_resyncs = self.silence_resyncs.saturating_add(1);
            return;
        }

        // Tier 2: Continuous micro-drift PI linear resampler (bit-exact inside deadband)
        let error = self.ema_post_pop - (self.target_post_pop as f32);
        if error > SERVO_DEADBAND_FRAMES && post_pop_slots > 4 {
            self.playback_rate = (1.0 + ((error - SERVO_DEADBAND_FRAMES) as f64) * SERVO_KP)
                .clamp(1.0005, SERVO_MAX_RATE);
        } else if error < -SERVO_DEADBAND_FRAMES {
            self.playback_rate = (1.0 + ((error + SERVO_DEADBAND_FRAMES) as f64) * SERVO_KP)
                .clamp(SERVO_MIN_RATE, 0.9995);
        } else {
            self.playback_rate = 1.0;
        }
    }

    #[inline(always)]
    fn pop_or_zero(&mut self, consumer: &mut Consumer<[f32; 2]>) -> [f32; 2] {
        match consumer.pop() {
            Ok(f) => f,
            Err(_) => {
                self.underruns = self.underruns.saturating_add(1);
                [0.0, 0.0]
            }
        }
    }

    #[inline(always)]
    fn next_frame(&mut self, consumer: &mut Consumer<[f32; 2]>) -> [f32; 2] {
        let mut out = if self.playback_rate == 1.0 && !self.has_curr {
            // Bit-exact 1:1 passthrough fast path
            let f = self.pop_or_zero(consumer);
            self.prev_frame = f;
            f
        } else if self.playback_rate == 1.0 && self.has_curr && self.frac_pos < 0.002 {
            // Smooth snap back into bit-exact 1:1 fast path with zero dropped/repeated samples
            let f = self.curr_frame;
            self.prev_frame = f;
            self.has_curr = false;
            self.frac_pos = 0.0;
            f
        } else {
            if !self.has_curr {
                self.curr_frame = self.pop_or_zero(consumer);
                self.has_curr = true;
                self.frac_pos = 0.0;
            }

            let step = if self.playback_rate == 1.0 {
                if self.frac_pos < 0.5 {
                    0.998
                } else {
                    1.002
                }
            } else {
                self.playback_rate
            };

            self.frac_pos += step;
            while self.frac_pos >= 1.0 {
                self.prev_frame = self.curr_frame;
                self.curr_frame = self.pop_or_zero(consumer);
                self.frac_pos -= 1.0;
            }

            let t = self.frac_pos as f32;
            [
                self.prev_frame[0] + (self.curr_frame[0] - self.prev_frame[0]) * t,
                self.prev_frame[1] + (self.curr_frame[1] - self.prev_frame[1]) * t,
            ]
        };

        if self.xfade_idx < self.xfade_len {
            let t = (self.xfade_idx + 1) as f32 / (self.xfade_len + 1) as f32;
            let old = self.xfade_old[self.xfade_idx];
            out[0] = old[0] * (1.0 - t) + out[0] * t;
            out[1] = old[1] * (1.0 - t) + out[1] * t;
            self.xfade_idx += 1;
        }

        if out[0].abs().max(out[1].abs()) < SILENCE_THRESHOLD {
            self.quiet_frames = self.quiet_frames.saturating_add(1);
        } else {
            self.quiet_frames = 0;
        }

        out
    }
}

struct OutputCallbackState {
    channels: usize,
    consumer: Consumer<[f32; 2]>,
    is_active: Arc<AtomicBool>,
    safety_lockout: Arc<AtomicBool>,
    output_started: Arc<AtomicBool>,
    stopping: AtomicBool,
    error_count: AtomicU32,
    silence_resync_count: AtomicU32,
    spike_snap_count: AtomicU32,
    underrun_count: AtomicU32,
    gain_ramp: f32,
    latency_ctrl: LatencyController,
}

struct HalOutputUnit {
    unit: sys::AudioUnit,
    state_ptr: *mut OutputCallbackState,
    sample_rate: f64,
    channels: u32,
}

unsafe impl Send for HalOutputUnit {}

impl HalOutputUnit {
    fn start(
        device_id: sys::AudioDeviceID,
        target_in_frames: u32,
        target_out_frames: u32,
        consumer: Consumer<[f32; 2]>,
        is_active: Arc<AtomicBool>,
        safety_lockout: Arc<AtomicBool>,
        output_started: Arc<AtomicBool>,
    ) -> Result<Self> {
        let raw_unit = RawAudioUnit::create()?;
        let unit = raw_unit.as_raw();

        unsafe {
            check_os_status(
                sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioOutputUnitProperty_CurrentDevice,
                    sys::kAudioUnitScope_Global,
                    0,
                    &device_id as *const sys::AudioDeviceID as *const c_void,
                    mem::size_of::<sys::AudioDeviceID>() as u32,
                ),
                "CurrentDevice(Output)",
            )?;

            set_device_buffer_frame_size(
                device_id,
                sys::kAudioObjectPropertyScopeOutput,
                target_out_frames,
            );

            // Query hardware output stream format (sample rate & channel count)
            let mut hw_asbd = sys::AudioStreamBasicDescription::default();
            let mut asbd_size = mem::size_of::<sys::AudioStreamBasicDescription>() as u32;
            let mut sample_rate = get_device_nominal_sample_rate(device_id).unwrap_or(48_000.0);
            let mut channels = 2u32;

            if sys::AudioUnitGetProperty(
                unit,
                sys::kAudioUnitProperty_StreamFormat,
                sys::kAudioUnitScope_Output,
                0,
                &mut hw_asbd as *mut _ as *mut c_void,
                &mut asbd_size,
            ) == 0
            {
                if hw_asbd.mSampleRate.is_finite()
                    && (8_000.0..=384_000.0).contains(&hw_asbd.mSampleRate)
                {
                    sample_rate = hw_asbd.mSampleRate;
                }
                if hw_asbd.mChannelsPerFrame > 0 {
                    channels = hw_asbd.mChannelsPerFrame.clamp(1, MAX_CHANNELS);
                }
            } else {
                let dev_ch = device_channel_count(device_id, sys::kAudioObjectPropertyScopeOutput);
                if dev_ch > 0 {
                    channels = dev_ch.clamp(1, MAX_CHANNELS);
                }
            }

            if !sample_rate.is_finite() || !(8_000.0..=384_000.0).contains(&sample_rate) {
                sample_rate = 48_000.0;
            }

            let asbd = make_f32_interleaved_asbd(sample_rate, channels);
            check_os_status(
                sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioUnitProperty_StreamFormat,
                    sys::kAudioUnitScope_Input,
                    0,
                    &asbd as *const sys::AudioStreamBasicDescription as *const c_void,
                    mem::size_of::<sys::AudioStreamBasicDescription>() as u32,
                ),
                "StreamFormat(Output)",
            )?;

            let max_frames = MAX_FRAMES_PER_SLICE;
            check_os_status(
                sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioUnitProperty_MaximumFramesPerSlice,
                    sys::kAudioUnitScope_Global,
                    0,
                    &max_frames as *const u32 as *const c_void,
                    mem::size_of::<u32>() as u32,
                ),
                "MaximumFramesPerSlice(Output)",
            )?;

            let state = Box::new(OutputCallbackState {
                channels: channels as usize,
                consumer,
                is_active,
                safety_lockout,
                output_started,
                stopping: AtomicBool::new(false),
                error_count: AtomicU32::new(0),
                silence_resync_count: AtomicU32::new(0),
                spike_snap_count: AtomicU32::new(0),
                underrun_count: AtomicU32::new(0),
                gain_ramp: 0.0,
                latency_ctrl: LatencyController::new(target_in_frames as usize, sample_rate),
            });
            let state_ptr = Box::into_raw(state);

            let cb = sys::AURenderCallbackStruct {
                inputProc: Some(output_render_callback),
                inputProcRefCon: state_ptr as *mut c_void,
            };
            if let Err(e) = check_os_status(
                sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioUnitProperty_SetRenderCallback,
                    sys::kAudioUnitScope_Input,
                    0,
                    &cb as *const sys::AURenderCallbackStruct as *const c_void,
                    mem::size_of::<sys::AURenderCallbackStruct>() as u32,
                ),
                "SetRenderCallback",
            ) {
                drop(raw_unit);
                drop(Box::from_raw(state_ptr));
                return Err(e);
            }

            if let Err(e) =
                check_os_status(sys::AudioUnitInitialize(unit), "AudioUnitInitialize(Output)")
            {
                let empty_cb = sys::AURenderCallbackStruct {
                    inputProc: None,
                    inputProcRefCon: ptr::null_mut(),
                };
                let _ = sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioUnitProperty_SetRenderCallback,
                    sys::kAudioUnitScope_Input,
                    0,
                    &empty_cb as *const _ as *const c_void,
                    mem::size_of::<sys::AURenderCallbackStruct>() as u32,
                );
                drop(raw_unit);
                drop(Box::from_raw(state_ptr));
                return Err(e);
            }

            if let Err(e) =
                check_os_status(sys::AudioOutputUnitStart(unit), "AudioOutputUnitStart(Output)")
            {
                let _ = sys::AudioOutputUnitStop(unit);
                let empty_cb = sys::AURenderCallbackStruct {
                    inputProc: None,
                    inputProcRefCon: ptr::null_mut(),
                };
                let _ = sys::AudioUnitSetProperty(
                    unit,
                    sys::kAudioUnitProperty_SetRenderCallback,
                    sys::kAudioUnitScope_Input,
                    0,
                    &empty_cb as *const _ as *const c_void,
                    mem::size_of::<sys::AURenderCallbackStruct>() as u32,
                );
                let _ = sys::AudioUnitUninitialize(unit);
                drop(raw_unit);
                drop(Box::from_raw(state_ptr));
                return Err(e);
            }

            Ok(Self {
                unit: raw_unit.into_raw(),
                state_ptr,
                sample_rate,
                channels,
            })
        }
    }

    fn error_count(&self) -> u32 {
        unsafe { (*self.state_ptr).error_count.load(Ordering::Relaxed) }
    }

    fn latency_stats(&self) -> (u32, u32, u32) {
        unsafe {
            let s = &*self.state_ptr;
            (
                s.silence_resync_count.load(Ordering::Relaxed),
                s.spike_snap_count.load(Ordering::Relaxed),
                s.underrun_count.load(Ordering::Relaxed),
            )
        }
    }
}

impl Drop for HalOutputUnit {
    fn drop(&mut self) {
        unsafe {
            // Strict 6-step teardown: signal stopping -> stop -> clear callback -> uninit -> dispose -> free state
            (*self.state_ptr).stopping.store(true, Ordering::Release);
            let _ = sys::AudioOutputUnitStop(self.unit);
            let empty_cb = sys::AURenderCallbackStruct {
                inputProc: None,
                inputProcRefCon: ptr::null_mut(),
            };
            let _ = sys::AudioUnitSetProperty(
                self.unit,
                sys::kAudioUnitProperty_SetRenderCallback,
                sys::kAudioUnitScope_Input,
                0,
                &empty_cb as *const _ as *const c_void,
                mem::size_of::<sys::AURenderCallbackStruct>() as u32,
            );
            let _ = sys::AudioUnitUninitialize(self.unit);
            let _ = sys::AudioComponentInstanceDispose(self.unit);
            drop(Box::from_raw(self.state_ptr));
        }
    }
}

unsafe fn zero_audio_buffers(buffers: &[sys::AudioBuffer]) {
    for buf in buffers {
        if !buf.mData.is_null() && buf.mDataByteSize > 0 {
            let f32_len = (buf.mDataByteSize as usize) / mem::size_of::<f32>();
            if f32_len > 0 {
                std::slice::from_raw_parts_mut(buf.mData as *mut f32, f32_len).fill(0.0);
            }
        }
    }
}

unsafe extern "C" fn output_render_callback(
    in_ref_con: *mut c_void,
    _io_action_flags: *mut sys::AudioUnitRenderActionFlags,
    _in_time_stamp: *const sys::AudioTimeStamp,
    _in_bus_number: sys::UInt32,
    in_number_frames: sys::UInt32,
    io_data: *mut sys::AudioBufferList,
) -> sys::OSStatus {
    if in_ref_con.is_null() || io_data.is_null() || in_number_frames == 0 {
        return 0;
    }

    let num_buffers = (*io_data).mNumberBuffers as usize;
    if num_buffers == 0 {
        return 0;
    }
    let buffers = std::slice::from_raw_parts_mut((*io_data).mBuffers.as_mut_ptr(), num_buffers);

    let state = &mut *(in_ref_con as *mut OutputCallbackState);
    state.output_started.store(true, Ordering::Release);

    if state.stopping.load(Ordering::Acquire) || state.channels == 0 {
        zero_audio_buffers(buffers);
        return 0;
    }

    let active = state.is_active.load(Ordering::Relaxed)
        && !state.safety_lockout.load(Ordering::Relaxed);

    if !active && state.gain_ramp <= 0.0 {
        zero_audio_buffers(buffers);
        let slots = state.consumer.slots();
        if slots > 0 {
            if let Ok(chunk) = state.consumer.read_chunk(slots) {
                chunk.commit_all();
            }
        }
        state.latency_ctrl.reset();
        return 0;
    }

    let req_frames = in_number_frames as usize;
    let ramp_target = if active { 1.0f32 } else { 0.0f32 };

    if num_buffers == 1 {
        // Interleaved buffer
        let buf = &mut buffers[0];
        if buf.mData.is_null() || buf.mDataByteSize == 0 {
            return 0;
        }
        let buf_channels = (buf.mNumberChannels as usize).max(1);
        let max_frames_in_buf =
            (buf.mDataByteSize as usize) / (buf_channels * mem::size_of::<f32>());
        let frames_to_write = req_frames.min(max_frames_in_buf);
        if frames_to_write == 0 {
            return 0;
        }

        state
            .latency_ctrl
            .begin_block(&mut state.consumer, frames_to_write);

        let data =
            std::slice::from_raw_parts_mut(buf.mData as *mut f32, frames_to_write * buf_channels);

        for frame in data.chunks_exact_mut(buf_channels) {
            if state.gain_ramp < ramp_target {
                state.gain_ramp = (state.gain_ramp + GAIN_RAMP_STEP).min(1.0);
            } else if state.gain_ramp > ramp_target {
                state.gain_ramp = (state.gain_ramp - GAIN_RAMP_STEP).max(0.0);
            }

            let [l, r] = state.latency_ctrl.next_frame(&mut state.consumer);
            let gain = state.gain_ramp;
            if buf_channels >= 2 {
                frame[0] = l * gain;
                frame[1] = r * gain;
                for ch in &mut frame[2..] {
                    *ch = 0.0;
                }
            } else {
                frame[0] = (l + r) * 0.5 * gain;
            }
        }
    } else {
        // Non-interleaved buffers (one AudioBuffer per channel)
        let mut frames_to_write = req_frames;
        for buf in buffers.iter() {
            if buf.mData.is_null() || buf.mDataByteSize == 0 {
                zero_audio_buffers(buffers);
                return 0;
            }
            let cap_frames = (buf.mDataByteSize as usize) / mem::size_of::<f32>();
            frames_to_write = frames_to_write.min(cap_frames);
        }
        if frames_to_write == 0 {
            return 0;
        }

        state
            .latency_ctrl
            .begin_block(&mut state.consumer, frames_to_write);

        for frame_idx in 0..frames_to_write {
            if state.gain_ramp < ramp_target {
                state.gain_ramp = (state.gain_ramp + GAIN_RAMP_STEP).min(1.0);
            } else if state.gain_ramp > ramp_target {
                state.gain_ramp = (state.gain_ramp - GAIN_RAMP_STEP).max(0.0);
            }

            let [l, r] = state.latency_ctrl.next_frame(&mut state.consumer);
            let gain = state.gain_ramp;

            let left_slice = std::slice::from_raw_parts_mut(
                buffers[0].mData as *mut f32,
                frames_to_write,
            );
            left_slice[frame_idx] = l * gain;

            let right_slice = std::slice::from_raw_parts_mut(
                buffers[1].mData as *mut f32,
                frames_to_write,
            );
            right_slice[frame_idx] = r * gain;

            for buf in &mut buffers[2..] {
                let extra =
                    std::slice::from_raw_parts_mut(buf.mData as *mut f32, frames_to_write);
                extra[frame_idx] = 0.0;
            }
        }
    }

    state
        .silence_resync_count
        .store(state.latency_ctrl.silence_resyncs, Ordering::Relaxed);
    state
        .spike_snap_count
        .store(state.latency_ctrl.spike_snaps, Ordering::Relaxed);
    state
        .underrun_count
        .store(state.latency_ctrl.underruns, Ordering::Relaxed);

    0
}

// ============================================================================
// Direct CoreAudio Helper & Device Discovery Functions
// ============================================================================

fn make_f32_interleaved_asbd(sample_rate: f64, channels: u32) -> sys::AudioStreamBasicDescription {
    let bytes_per_frame = 4 * channels;
    sys::AudioStreamBasicDescription {
        mSampleRate: sample_rate,
        mFormatID: sys::kAudioFormatLinearPCM,
        mFormatFlags: sys::kAudioFormatFlagIsFloat | sys::kAudioFormatFlagIsPacked,
        mBytesPerPacket: bytes_per_frame,
        mFramesPerPacket: 1,
        mBytesPerFrame: bytes_per_frame,
        mChannelsPerFrame: channels,
        mBitsPerChannel: 32,
        mReserved: 0,
    }
}

fn set_device_buffer_frame_size(
    device_id: sys::AudioDeviceID,
    scope: sys::AudioObjectPropertyScope,
    requested_frames: u32,
) {
    let clamped = clamp_buffer_frame_size(device_id, scope, requested_frames);
    let addr = sys::AudioObjectPropertyAddress {
        mSelector: sys::kAudioDevicePropertyBufferFrameSize,
        mScope: scope,
        mElement: sys::kAudioObjectPropertyElementMaster,
    };
    unsafe {
        let status = sys::AudioObjectSetPropertyData(
            device_id,
            &addr,
            0,
            ptr::null(),
            mem::size_of::<u32>() as u32,
            &clamped as *const u32 as *const c_void,
        );
        if status != 0 {
            warn!(
                "Could not set buffer frame size to {} (OSStatus {})",
                clamped, status
            );
        }
    }
}

fn clamp_buffer_frame_size(
    device_id: sys::AudioDeviceID,
    scope: sys::AudioObjectPropertyScope,
    requested: u32,
) -> u32 {
    let addr = sys::AudioObjectPropertyAddress {
        mSelector: sys::kAudioDevicePropertyBufferFrameSizeRange,
        mScope: scope,
        mElement: sys::kAudioObjectPropertyElementMaster,
    };
    let mut range = sys::AudioValueRange {
        mMinimum: 0.0,
        mMaximum: 0.0,
    };
    let mut size = mem::size_of::<sys::AudioValueRange>() as u32;
    unsafe {
        if sys::AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            &mut range as *mut _ as *mut c_void,
        ) == 0
            && range.mMinimum.is_finite()
            && range.mMaximum.is_finite()
            && range.mMaximum >= range.mMinimum
            && range.mMaximum >= 1.0
        {
            let min_f = (range.mMinimum.ceil() as u32).max(1);
            let max_f = (range.mMaximum.floor() as u32).max(min_f);
            return requested.clamp(min_f, max_f);
        }
    }
    requested.max(16)
}

fn check_os_status(status: sys::OSStatus, op: &str) -> Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(anyhow!("CoreAudio {} failed with OSStatus {}", op, status))
    }
}

fn enumerate_audio_device_ids() -> Vec<sys::AudioDeviceID> {
    let addr = sys::AudioObjectPropertyAddress {
        mSelector: sys::kAudioHardwarePropertyDevices,
        mScope: sys::kAudioObjectPropertyScopeGlobal,
        mElement: sys::kAudioObjectPropertyElementMaster,
    };

    unsafe {
        let mut size: u32 = 0;
        if sys::AudioObjectGetPropertyDataSize(
            sys::kAudioObjectSystemObject,
            &addr,
            0,
            ptr::null(),
            &mut size,
        ) != 0
            || size == 0
        {
            return Vec::new();
        }
        let count = (size as usize) / mem::size_of::<sys::AudioDeviceID>();
        let mut ids = vec![0 as sys::AudioDeviceID; count];
        if sys::AudioObjectGetPropertyData(
            sys::kAudioObjectSystemObject,
            &addr,
            0,
            ptr::null(),
            &mut size,
            ids.as_mut_ptr() as *mut c_void,
        ) != 0
        {
            return Vec::new();
        }
        let actual_count = ((size as usize) / mem::size_of::<sys::AudioDeviceID>()).min(ids.len());
        ids.truncate(actual_count);
        ids
    }
}

fn get_default_device_id(is_input: bool) -> Option<sys::AudioDeviceID> {
    let addr = sys::AudioObjectPropertyAddress {
        mSelector: if is_input {
            sys::kAudioHardwarePropertyDefaultInputDevice
        } else {
            sys::kAudioHardwarePropertyDefaultOutputDevice
        },
        mScope: sys::kAudioObjectPropertyScopeGlobal,
        mElement: sys::kAudioObjectPropertyElementMaster,
    };
    let mut id: sys::AudioDeviceID = 0;
    let mut size = mem::size_of::<sys::AudioDeviceID>() as u32;
    unsafe {
        if sys::AudioObjectGetPropertyData(
            sys::kAudioObjectSystemObject,
            &addr,
            0,
            ptr::null(),
            &mut size,
            &mut id as *mut _ as *mut c_void,
        ) == 0
            && id != 0
        {
            Some(id)
        } else {
            None
        }
    }
}

fn is_device_alive(id: sys::AudioDeviceID) -> bool {
    let addr = sys::AudioObjectPropertyAddress {
        mSelector: sys::kAudioDevicePropertyDeviceIsAlive,
        mScope: sys::kAudioObjectPropertyScopeGlobal,
        mElement: sys::kAudioObjectPropertyElementMaster,
    };
    let mut alive: u32 = 0;
    let mut size = mem::size_of::<u32>() as u32;
    unsafe {
        if sys::AudioObjectGetPropertyData(
            id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            &mut alive as *mut _ as *mut c_void,
        ) == 0
        {
            alive != 0
        } else {
            false
        }
    }
}

fn get_device_transport_type(id: sys::AudioDeviceID) -> u32 {
    let addr = sys::AudioObjectPropertyAddress {
        mSelector: sys::kAudioDevicePropertyTransportType,
        mScope: sys::kAudioObjectPropertyScopeGlobal,
        mElement: sys::kAudioObjectPropertyElementMaster,
    };
    let mut transport: u32 = 0;
    let mut size = mem::size_of::<u32>() as u32;
    unsafe {
        if sys::AudioObjectGetPropertyData(
            id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            &mut transport as *mut _ as *mut c_void,
        ) == 0
        {
            transport
        } else {
            0
        }
    }
}

fn get_device_nominal_sample_rate(id: sys::AudioDeviceID) -> Option<f64> {
    let addr = sys::AudioObjectPropertyAddress {
        mSelector: sys::kAudioDevicePropertyNominalSampleRate,
        mScope: sys::kAudioObjectPropertyScopeGlobal,
        mElement: sys::kAudioObjectPropertyElementMaster,
    };
    let mut rate: f64 = 0.0;
    let mut size = mem::size_of::<f64>() as u32;
    unsafe {
        if sys::AudioObjectGetPropertyData(
            id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            &mut rate as *mut _ as *mut c_void,
        ) == 0
            && rate.is_finite()
            && (8_000.0..=384_000.0).contains(&rate)
        {
            Some(rate)
        } else {
            None
        }
    }
}

fn device_channel_count(id: sys::AudioDeviceID, scope: sys::AudioObjectPropertyScope) -> u32 {
    let addr = sys::AudioObjectPropertyAddress {
        mSelector: sys::kAudioDevicePropertyStreamConfiguration,
        mScope: scope,
        mElement: sys::kAudioObjectPropertyElementMaster,
    };
    unsafe {
        let mut size: u32 = 0;
        if sys::AudioObjectGetPropertyDataSize(id, &addr, 0, ptr::null(), &mut size) != 0
            || (size as usize) < mem::size_of::<sys::AudioBufferList>()
        {
            return 0;
        }
        // 8-byte aligned backing storage for AudioBufferList
        let u64_len = (size as usize).div_ceil(8);
        let mut aligned_buf = vec![0u64; u64_len];
        if sys::AudioObjectGetPropertyData(
            id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            aligned_buf.as_mut_ptr() as *mut c_void,
        ) != 0
        {
            return 0;
        }
        let list = &*(aligned_buf.as_ptr() as *const sys::AudioBufferList);
        let num_buffers = list.mNumberBuffers as usize;
        let header_size = mem::size_of::<u32>() + mem::size_of::<u32>(); // mNumberBuffers + padding before mBuffers
        let available_bytes = (size as usize).saturating_sub(header_size);
        let max_buffers = available_bytes / mem::size_of::<sys::AudioBuffer>();
        let safe_count = num_buffers.min(max_buffers);
        let buffers = std::slice::from_raw_parts(list.mBuffers.as_ptr(), safe_count);
        buffers.iter().map(|b| b.mNumberChannels).sum()
    }
}

fn get_device_name(id: sys::AudioDeviceID) -> Option<String> {
    let addr = sys::AudioObjectPropertyAddress {
        mSelector: sys::kAudioDevicePropertyDeviceNameCFString,
        mScope: sys::kAudioObjectPropertyScopeGlobal,
        mElement: sys::kAudioObjectPropertyElementMaster,
    };
    unsafe {
        let mut cf_str: sys::CFStringRef = ptr::null();
        let mut size = mem::size_of::<sys::CFStringRef>() as u32;
        if sys::AudioObjectGetPropertyData(
            id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            &mut cf_str as *mut _ as *mut c_void,
        ) != 0
            || cf_str.is_null()
        {
            return None;
        }

        let len = sys::CFStringGetLength(cf_str);
        let max_utf8 = sys::CFStringGetMaximumSizeForEncoding(len, sys::kCFStringEncodingUTF8);
        let buf_len = (max_utf8.max(0) as usize + 1).clamp(256, 4096);
        let mut buf = vec![0 as c_char; buf_len];

        let ok = sys::CFStringGetCString(
            cf_str,
            buf.as_mut_ptr(),
            buf.len() as sys::CFIndex,
            sys::kCFStringEncodingUTF8,
        );
        sys::CFRelease(cf_str as *const c_void);

        if ok != 0 {
            Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
        } else {
            None
        }
    }
}

enum OutputDiscovery {
    Headphones { id: sys::AudioDeviceID, name: String },
    Speakers(String),
    None,
}

fn find_headphone_output_device() -> OutputDiscovery {
    let ids = enumerate_audio_device_ids();
    let mut fallback_external_headphones: Option<(sys::AudioDeviceID, String)> = None;
    let mut detected_speakers: Option<String> = None;

    for id in ids {
        if !is_device_alive(id) {
            continue;
        }
        if device_channel_count(id, sys::kAudioObjectPropertyScopeOutput) == 0 {
            continue;
        }
        let Some(name) = get_device_name(id) else {
            continue;
        };
        let lower = name.to_lowercase();
        let transport = get_device_transport_type(id);

        if transport == sys::kAudioDeviceTransportTypeBuiltIn && lower.contains("headphone") {
            return OutputDiscovery::Headphones { id, name };
        }

        if lower.contains("external headphones")
            && transport != sys::kAudioDeviceTransportTypeUSB
            && transport != sys::kAudioDeviceTransportTypeBluetooth
            && transport != sys::kAudioDeviceTransportTypeBluetoothLE
        {
            fallback_external_headphones = Some((id, name));
            continue;
        }

        if transport == sys::kAudioDeviceTransportTypeBuiltIn
            && (lower.contains("speakers")
                || lower.contains("macbook")
                || lower.contains("built-in"))
        {
            detected_speakers = Some(name);
        }
    }

    if let Some((id, name)) = fallback_external_headphones {
        return OutputDiscovery::Headphones { id, name };
    }
    if let Some(speaker_name) = detected_speakers {
        return OutputDiscovery::Speakers(speaker_name);
    }
    OutputDiscovery::None
}

fn find_microphone_input_device() -> Option<(sys::AudioDeviceID, String)> {
    let ids = enumerate_audio_device_ids();
    let mut internal_mic: Option<(sys::AudioDeviceID, String)> = None;

    for id in ids {
        if !is_device_alive(id) {
            continue;
        }
        if device_channel_count(id, sys::kAudioObjectPropertyScopeInput) == 0 {
            continue;
        }
        let Some(name) = get_device_name(id) else {
            continue;
        };
        let lower = name.to_lowercase();
        let transport = get_device_transport_type(id);

        if transport == sys::kAudioDeviceTransportTypeBuiltIn
            && (lower.contains("external microphone") || lower.contains("headset"))
        {
            return Some((id, name));
        }

        if transport == sys::kAudioDeviceTransportTypeBuiltIn
            && (lower.contains("macbook")
                || lower.contains("built-in")
                || lower.contains("internal")
                || lower.contains("microphone"))
            && internal_mic.is_none()
        {
            internal_mic = Some((id, name));
        }
    }

    if internal_mic.is_some() {
        return internal_mic;
    }

    if let Some(default_id) = get_default_device_id(true) {
        if is_device_alive(default_id)
            && device_channel_count(default_id, sys::kAudioObjectPropertyScopeInput) > 0
        {
            let name = get_device_name(default_id).unwrap_or_else(|| "Default Input".to_string());
            return Some((default_id, name));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_list_all_devices_direct_coreaudio() {
        configure_coreaudio_background_runloop();
        let ids = enumerate_audio_device_ids();
        assert!(!ids.is_empty(), "Expected at least one CoreAudio device");

        println!("\n=== DIRECT COREAUDIO DEVICES ===");
        for id in ids {
            let name = get_device_name(id).unwrap_or_else(|| "<unnamed>".to_string());
            let in_ch = device_channel_count(id, sys::kAudioObjectPropertyScopeInput);
            let out_ch = device_channel_count(id, sys::kAudioObjectPropertyScopeOutput);
            let transport = get_device_transport_type(id);
            let alive = is_device_alive(id);
            println!(
                "ID={} Name='{}' In={}ch Out={}ch Transport=0x{:08x} Alive={}",
                id, name, in_ch, out_ch, transport, alive
            );
        }

        match find_headphone_output_device() {
            OutputDiscovery::Headphones { id, name } => {
                println!("Detected Headphones: '{}' (id={})", name, id);
            }
            OutputDiscovery::Speakers(name) => {
                println!("Detected Speakers (locked out): '{}'", name);
            }
            OutputDiscovery::None => {
                println!("No built-in output detected");
            }
        }
        println!("Detected Mic: {:?}", find_microphone_input_device());
    }

    #[test]
    fn test_audio_engine_stress_and_bounded_shutdown() {
        let state_updates = Arc::new(Mutex::new(Vec::<HeadphoneState>::new()));
        let updates_clone = state_updates.clone();

        let engine = AudioEngine::new(
            DEFAULT_PRESET_INDEX,
            HumFilterMode::HumAuto,
            MainsFrequency::Hz60,
            Box::new(move |state| {
                if let Ok(mut list) = updates_clone.lock() {
                    list.push(state.clone());
                }
            }),
            Box::new(|_| {}),
        )
        .expect("AudioEngine::new must never fail even if hardware changes");

        // Let initial async discovery settle briefly
        thread::sleep(Duration::from_millis(150));

        // Hammer toggle, sliders (including NaN/Inf/out-of-range), presets, refresh, suspend/resume
        for i in 0..100 {
            engine.set_active(i % 2 == 0);
            engine.set_input_volume((i as f32) * 0.02);
            engine.set_reverb_wet((i as f32) * 0.01);
            engine.set_hum_filter_mode(HumFilterMode::from_u8((i % 5) as u8));
        }
        engine.set_input_volume(f32::NAN);
        engine.set_input_volume(f32::INFINITY);
        engine.set_reverb_wet(f32::NAN);
        engine.set_reverb_wet(-5.0);
        assert_eq!(engine.get_input_volume(), 0.0);
        assert_eq!(engine.get_reverb_wet(), 0.0);

        for preset in [0usize, 1, 2, 3, 4, 5, 6, 99] {
            engine.set_buffer_preset(preset);
            thread::sleep(Duration::from_millis(15));
        }

        engine.request_refresh_devices();
        engine.suspend();
        thread::sleep(Duration::from_millis(40));
        engine.resume();
        thread::sleep(Duration::from_millis(80));

        engine.begin_shutdown();
        let finished = engine.wait_shutdown(Duration::from_secs(2));
        assert!(finished, "AudioEngine shutdown must complete within 2 seconds");
    }

    #[test]
    fn test_silence_gated_resync_trims_without_starving() {
        let (mut prod, mut cons) = RingBuffer::<[f32; 2]>::new(RING_BUFFER_CAPACITY_FRAMES);
        let mut ctrl = LatencyController::new(32, 48_000.0);

        // Pre-load 180 excess quiet frames (~3.75 ms drift; loop pushes 128 before begin_block)
        for _ in 0..180 {
            prod.push([0.0005, 0.0005]).unwrap();
        }

        // Simulate 400 ms of quiet 128-frame callbacks (150 * 128 = 19,200 frames)
        for _ in 0..150 {
            for _ in 0..128 {
                prod.push([0.0005, 0.0005]).unwrap();
            }
            ctrl.begin_block(&mut cons, 128);
            for _ in 0..128 {
                let out = ctrl.next_frame(&mut cons);
                assert!(out[0].is_finite() && out[1].is_finite());
            }
        }

        assert!(
            ctrl.silence_resyncs >= 1,
            "Expected Tier 1 silence-gated resync to trigger after 300ms quiet"
        );
        assert_eq!(ctrl.underruns, 0, "Trim must never starve req_frames");
        assert!(
            cons.slots() <= ctrl.target_post_pop + 8,
            "Expected queue trimmed near target {}, got {}",
            ctrl.target_post_pop,
            cons.slots()
        );
    }

    #[test]
    fn test_silence_gate_suppressed_during_speech_and_servo_converges() {
        let (mut prod, mut cons) = RingBuffer::<[f32; 2]>::new(RING_BUFFER_CAPACITY_FRAMES);
        let mut ctrl = LatencyController::new(32, 48_000.0);
        let mut phase = 0.0f64;
        let omega = 2.0 * std::f64::consts::PI * 440.0 / 48_000.0;

        let mut next_sine = || {
            let s = (phase.sin() * 0.2) as f32;
            phase += omega;
            [s, s]
        };

        // Pre-load 120 excess active frames (~2.5 ms drift; loop pushes 128 before begin_block)
        for _ in 0..120 {
            prod.push(next_sine()).unwrap();
        }

        let mut prev_out = 0.0f32;
        let mut max_delta = 0.0f32;

        // Run ~3 seconds of continuous speech callbacks
        for block in 0..1125 {
            for _ in 0..128 {
                prod.push(next_sine()).unwrap();
            }
            ctrl.begin_block(&mut cons, 128);
            for i in 0..128 {
                let out = ctrl.next_frame(&mut cons);
                if block > 0 || i > 0 {
                    max_delta = max_delta.max((out[0] - prev_out).abs());
                }
                prev_out = out[0];
            }
        }

        assert_eq!(
            ctrl.silence_resyncs, 0,
            "Silence gate must not trigger during active speech"
        );
        assert_eq!(ctrl.spike_snaps, 0);
        assert_eq!(ctrl.underruns, 0);
        assert!(
            cons.slots() <= ctrl.target_post_pop + 20,
            "Tier 2 servo failed to converge: remaining slots = {}, target = {}",
            cons.slots(),
            ctrl.target_post_pop
        );
        assert!(
            max_delta < 0.03,
            "Expected click-free waveform during servo convergence, got max_delta={}",
            max_delta
        );
    }

    #[test]
    fn test_continuous_clock_drift_50ppm_stays_locked() {
        let (mut prod, mut cons) = RingBuffer::<[f32; 2]>::new(RING_BUFFER_CAPACITY_FRAMES);
        let mut ctrl = LatencyController::new(32, 48_000.0);
        let mut phase = 0.0f64;
        let omega = 2.0 * std::f64::consts::PI * 330.0 / 48_000.0;

        let mut next_sine = || {
            let s = (phase.sin() * 0.25) as f32;
            phase += omega;
            [s, s]
        };

        // Initial cushion = target_post_pop (32 frames)
        for _ in 0..ctrl.target_post_pop {
            prod.push(next_sine()).unwrap();
        }

        // Simulate 5 minutes (14,400,000 frames) with +50 ppm producer skew (+1 frame every 20,000 frames)
        let mut produced_counter: usize = 0;
        let mut max_slots_seen: usize = 0;

        for _ in 0..112_500 {
            for _ in 0..128 {
                prod.push(next_sine()).unwrap();
                produced_counter += 1;
                if produced_counter.is_multiple_of(20_000) {
                    prod.push(next_sine()).unwrap();
                }
            }
            ctrl.begin_block(&mut cons, 128);
            for _ in 0..128 {
                let _ = ctrl.next_frame(&mut cons);
            }
            max_slots_seen = max_slots_seen.max(cons.slots());
        }

        assert_eq!(ctrl.underruns, 0);
        assert_eq!(ctrl.spike_snaps, 0);
        assert_eq!(ctrl.silence_resyncs, 0);
        assert!(
            max_slots_seen <= ctrl.target_post_pop + 45,
            "50ppm drift escaped lock: max_slots_seen={}, target={}",
            max_slots_seen,
            ctrl.target_post_pop
        );
    }

    #[test]
    fn test_emergency_spike_snap_crossfades_cleanly() {
        let (mut prod, mut cons) = RingBuffer::<[f32; 2]>::new(RING_BUFFER_CAPACITY_FRAMES);
        let mut ctrl = LatencyController::new(32, 48_000.0);
        let omega = 2.0 * std::f64::consts::PI * 440.0 / 48_000.0;

        // Inject 128 + 800 frame backlog spike
        for i in 0..(128 + 800) {
            let s = ((i as f64 * omega).sin() * 0.3) as f32;
            prod.push([s, s]).unwrap();
        }

        ctrl.begin_block(&mut cons, 128);
        let mut max_delta = 0.0f32;
        let mut prev = 0.0f32;
        for i in 0..128 {
            let out = ctrl.next_frame(&mut cons);
            assert!(out[0].is_finite() && out[1].is_finite());
            assert!(out[0].abs() <= 0.35 && out[1].abs() <= 0.35);
            if i > 0 {
                max_delta = max_delta.max((out[0] - prev).abs());
            }
            prev = out[0];
        }

        assert_eq!(ctrl.spike_snaps, 1);
        assert_eq!(ctrl.underruns, 0);
        assert_eq!(cons.slots(), ctrl.target_post_pop);
        assert!(
            max_delta < 0.05,
            "Crossfaded spike snap produced large step: {}",
            max_delta
        );
    }
}
