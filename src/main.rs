#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
compile_error!("MicMirror is exclusively engineered for Apple Silicon macOS (aarch64-apple-darwin).");

mod audio;
mod reverb;

use anyhow::Result;
use audio::{
    configure_coreaudio_background_runloop, AudioEngine, HeadphoneState, DEFAULT_PRESET_INDEX,
};
use log::{error, info};
use std::ffi::CString;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

#[repr(C)]
pub struct AppCallbacks {
    pub on_toggle_active: extern "C" fn(bool),
    pub on_buffer_preset_changed: extern "C" fn(u32),
    pub on_input_volume_changed: extern "C" fn(f32),
    pub on_reverb_changed: extern "C" fn(f32),
    pub on_system_sleep: extern "C" fn(),
    pub on_system_wake: extern "C" fn(),
    pub on_begin_shutdown: extern "C" fn(),
    pub on_wait_shutdown: extern "C" fn(u32),
}

extern "C" {
    fn micmirror_ui_init(
        callbacks: AppCallbacks,
        initial_preset_idx: u32,
        initial_input_vol: f32,
        initial_reverb_wet: f32,
        initial_active: bool,
    );
    fn micmirror_ui_set_headphone_state(connected: bool, device_name: *const std::os::raw::c_char);
    fn micmirror_ui_run();
}

static GLOBAL_ENGINE: OnceLock<Arc<AudioEngine>> = OnceLock::new();

fn with_engine<F: FnOnce(&AudioEngine)>(op: F) {
    if let Some(engine) = GLOBAL_ENGINE.get() {
        let _ = catch_unwind(AssertUnwindSafe(|| op(engine.as_ref())));
    }
}

extern "C" fn callback_toggle_active(active: bool) {
    info!("UI: Toggle active -> {}", active);
    with_engine(|eng| eng.set_active(active));
}

extern "C" fn callback_buffer_preset_changed(preset_idx: u32) {
    info!("UI: Buffer preset selected -> index {}", preset_idx);
    with_engine(|eng| eng.set_buffer_preset(preset_idx as usize));
}

extern "C" fn callback_input_volume_changed(volume: f32) {
    with_engine(|eng| eng.set_input_volume(volume));
}

extern "C" fn callback_reverb_changed(wet: f32) {
    with_engine(|eng| eng.set_reverb_wet(wet));
}

extern "C" fn callback_system_sleep() {
    with_engine(|eng| eng.suspend());
}

extern "C" fn callback_system_wake() {
    with_engine(|eng| eng.resume());
}

extern "C" fn callback_begin_shutdown() {
    info!("UI: Begin non-blocking shutdown");
    with_engine(|eng| eng.begin_shutdown());
}

extern "C" fn callback_wait_shutdown(timeout_ms: u32) {
    with_engine(|eng| {
        eng.wait_shutdown(Duration::from_millis(timeout_ms as u64));
    });
}

fn push_headphone_state_to_ui(headphone_state: &HeadphoneState) {
    let (connected, status_msg): (bool, Option<CString>) = match headphone_state {
        HeadphoneState::Connected(name) => {
            let clean: String = name.chars().filter(|&c| c != '\0').collect();
            (true, CString::new(clean).ok())
        }
        HeadphoneState::NoMicrophone(_) => (
            false,
            CString::new("No Microphone Detected").ok(),
        ),
        HeadphoneState::DisconnectedSpeakersDetected(_) | HeadphoneState::NotFound => (false, None),
    };

    unsafe {
        micmirror_ui_set_headphone_state(
            connected,
            status_msg.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
        );
    }
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    info!("Starting MicMirror - Apple Silicon Ultra-Low Latency Sidetone");

    // Decouple CoreAudio HAL notifications from AppKit's Main RunLoop before any CoreAudio calls
    configure_coreaudio_background_runloop();

    let initial_preset = DEFAULT_PRESET_INDEX;
    let initial_vol = 0.75f32;
    let initial_reverb = 0.0f32;
    let initial_active = true;

    let callbacks = AppCallbacks {
        on_toggle_active: callback_toggle_active,
        on_buffer_preset_changed: callback_buffer_preset_changed,
        on_input_volume_changed: callback_input_volume_changed,
        on_reverb_changed: callback_reverb_changed,
        on_system_sleep: callback_system_sleep,
        on_system_wake: callback_system_wake,
        on_begin_shutdown: callback_begin_shutdown,
        on_wait_shutdown: callback_wait_shutdown,
    };

    // Initialize native Cocoa menu bar UI on the Main Thread BEFORE starting AudioControl thread
    unsafe {
        micmirror_ui_init(
            callbacks,
            initial_preset as u32,
            initial_vol,
            initial_reverb,
            initial_active,
        );
        // Start in locked/checking state until async AudioControl thread reports initial device status
        micmirror_ui_set_headphone_state(false, std::ptr::null());
    }

    let engine = match AudioEngine::new(
        initial_preset,
        Box::new(|headphone_state| {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                push_headphone_state_to_ui(headphone_state);
            }));
        }),
    ) {
        Ok(eng) => Arc::new(eng),
        Err(err) => {
            error!("Failed to initialize audio engine: {:#}", err);
            std::process::exit(1);
        }
    };

    let _ = GLOBAL_ENGINE.set(engine);

    // Enter macOS AppKit main run loop
    unsafe {
        micmirror_ui_run();
    }

    Ok(())
}
