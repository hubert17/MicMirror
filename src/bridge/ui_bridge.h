#ifndef UI_BRIDGE_H
#define UI_BRIDGE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct {
    void (* _Nonnull on_toggle_active)(bool active);
    void (* _Nonnull on_buffer_preset_changed)(uint32_t index);
    void (* _Nonnull on_input_volume_changed)(float volume);
    void (* _Nonnull on_reverb_changed)(float wet);
    void (* _Nonnull on_hum_filter_changed)(uint32_t mode);
    void (* _Nonnull on_system_sleep)(void);
    void (* _Nonnull on_system_wake)(void);
    void (* _Nonnull on_begin_shutdown)(void);
    void (* _Nonnull on_wait_shutdown)(uint32_t timeout_ms);
} AppCallbacks;

// Initialize the native AppKit menu bar UI
void micmirror_ui_init(
    AppCallbacks callbacks,
    uint32_t initial_preset_idx,
    float initial_input_vol,
    float initial_reverb_wet,
    uint32_t initial_hum_filter_mode,
    uint32_t initial_mains_hz,
    bool initial_active
);

// Query platform power/locale hints for stateless smart defaults
bool micmirror_platform_has_internal_battery(void);
void micmirror_platform_region_code(char * _Nonnull out_buf, size_t buf_len);

// Update status from audio engine (e.g. headphone plugged/unplugged)
void micmirror_ui_set_headphone_state(bool connected, const char* _Nullable device_name);

// Update detected AC mains frequency label when HumAuto locks acoustically
void micmirror_ui_set_detected_mains_hz(uint32_t hz);

// Update toggle switch state from audio engine
void micmirror_ui_set_active(bool active);

// Run the NSApplication main run loop
void micmirror_ui_run(void);

#ifdef __cplusplus
}
#endif

#endif // UI_BRIDGE_H
