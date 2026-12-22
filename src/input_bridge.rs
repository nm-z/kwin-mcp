/// Virtual input device exposed over D-Bus as `org.kde.KWin.InputDevice`.
///
/// Stores all property values in-memory. The KCM reads/writes these directly;
/// no libinput backend is wired up yet (MVP).
pub struct InputDevice {
    // identity
    is_pointer: bool,
    is_keyboard: bool,
    dev_name: String,
    sys_name: String,
    vendor: u32,
    product: u32,

    // configurable state
    enabled: bool,
    left_handed: bool,
    natural_scroll: bool,
    middle_emulation: bool,
    pointer_acceleration: f64,
    accel_profile_flat: bool,
    accel_profile_adaptive: bool,
    accel_profile_custom: bool,
    accel_custom_points_fallback: String,
    accel_custom_points_motion: String,
    accel_custom_points_scroll: String,
    scroll_factor: f64,
    output_name: String,
    orientation: i32,
    calibration_matrix: String,
    disable_while_typing: bool,
    disable_events_on_external_mouse: bool,
    tap_to_click: bool,
    lmr_tap_button_map: bool,
    tap_and_drag: bool,
    tap_drag_lock: bool,
    scroll_two_finger: bool,
    scroll_edge: bool,
    scroll_on_button_down: bool,
    scroll_button: u32,
    click_method_areas: bool,
    click_method_clickfinger: bool,
    map_to_workspace: bool,
    pressure_curve: String,
    output_area: (f64, f64, f64, f64),
    input_area: (f64, f64, f64, f64),
    pressure_range_min: f64,
    pressure_range_max: f64,
    tablet_tool_is_relative: bool,
}

impl InputDevice {
    pub fn new_pointer(sys_name: String) -> Self {
        Self {
            is_pointer: true,
            is_keyboard: false,
            dev_name: "kwin-mcp-virtual-mouse".into(),
            sys_name,
            vendor: 0x1234,
            product: 0x5678,
            enabled: true,
            left_handed: false,
            natural_scroll: false,
            middle_emulation: false,
            pointer_acceleration: 0.0,
            accel_profile_flat: false,
            accel_profile_adaptive: true,
            accel_profile_custom: false,
            accel_custom_points_fallback: String::new(),
            accel_custom_points_motion: String::new(),
            accel_custom_points_scroll: String::new(),
            scroll_factor: 1.0,
            output_name: String::new(),
            orientation: 0,
            calibration_matrix: String::new(),
            disable_while_typing: false,
            disable_events_on_external_mouse: false,
            tap_to_click: false,
            lmr_tap_button_map: false,
            tap_and_drag: false,
            tap_drag_lock: false,
            scroll_two_finger: false,
            scroll_edge: false,
            scroll_on_button_down: false,
            scroll_button: 0,
            click_method_areas: false,
            click_method_clickfinger: false,
            map_to_workspace: false,
            pressure_curve: String::new(),
            output_area: (0.0, 0.0, 0.0, 0.0),
            input_area: (0.0, 0.0, 0.0, 0.0),
            pressure_range_min: 0.0,
            pressure_range_max: 0.0,
            tablet_tool_is_relative: false,
        }
    }

    pub fn new_keyboard(sys_name: String) -> Self {
        Self {
            is_pointer: false,
            is_keyboard: true,
            dev_name: "kwin-mcp-virtual-keyboard".into(),
            sys_name,
            vendor: 0x1234,
            product: 0x5678,
            enabled: true,
            left_handed: false,
            natural_scroll: false,
            middle_emulation: false,
            pointer_acceleration: 0.0,
            accel_profile_flat: false,
            accel_profile_adaptive: false,
            accel_profile_custom: false,
            accel_custom_points_fallback: String::new(),
            accel_custom_points_motion: String::new(),
            accel_custom_points_scroll: String::new(),
            scroll_factor: 1.0,
            output_name: String::new(),
            orientation: 0,
            calibration_matrix: String::new(),
            disable_while_typing: false,
            disable_events_on_external_mouse: false,
            tap_to_click: false,
            lmr_tap_button_map: false,
            tap_and_drag: false,
            tap_drag_lock: false,
            scroll_two_finger: false,
            scroll_edge: false,
            scroll_on_button_down: false,
            scroll_button: 0,
            click_method_areas: false,
            click_method_clickfinger: false,
            map_to_workspace: false,
            pressure_curve: String::new(),
            output_area: (0.0, 0.0, 0.0, 0.0),
            input_area: (0.0, 0.0, 0.0, 0.0),
            pressure_range_min: 0.0,
            pressure_range_max: 0.0,
            tablet_tool_is_relative: false,
        }
    }
}

#[zbus::interface(name = "org.kde.KWin.InputDevice")]
impl InputDevice {
    // ── Read-only identity properties ────────────────────────────────────

    #[zbus(property, name = "keyboard")]
    fn keyboard(&self) -> bool {
        self.is_keyboard
    }

    #[zbus(property, name = "alphaNumericKeyboard")]
    fn alpha_numeric_keyboard(&self) -> bool {
        self.is_keyboard
    }

    #[zbus(property, name = "pointer")]
    fn pointer(&self) -> bool {
        self.is_pointer
    }

    #[zbus(property, name = "touchpad")]
    fn touchpad(&self) -> bool {
        false
    }

    #[zbus(property, name = "touch")]
    fn touch(&self) -> bool {
        false
    }

    #[zbus(property, name = "tabletTool")]
    fn tablet_tool(&self) -> bool {
        false
    }

    #[zbus(property, name = "tabletPad")]
    fn tablet_pad(&self) -> bool {
        false
    }

    #[zbus(property, name = "gestureSupport")]
    fn gesture_support(&self) -> bool {
        false
    }

    #[zbus(property, name = "name")]
    fn dev_name(&self) -> &str {
        &self.dev_name
    }

    #[zbus(property, name = "sysName")]
    fn sys_name(&self) -> &str {
        &self.sys_name
    }

    #[zbus(property, name = "size")]
    fn size(&self) -> (f64, f64) {
        (0.0, 0.0)
    }

    #[zbus(property, name = "product")]
    fn product(&self) -> u32 {
        self.product
    }

    #[zbus(property, name = "vendor")]
    fn vendor(&self) -> u32 {
        self.vendor
    }

    #[zbus(property, name = "supportsDisableEvents")]
    fn supports_disable_events(&self) -> bool {
        false
    }

    #[zbus(property, name = "enabledByDefault")]
    fn enabled_by_default(&self) -> bool {
        true
    }

    #[zbus(property, name = "supportedButtons")]
    fn supported_buttons(&self) -> i32 {
        if self.is_pointer { 7 } else { 0 }
    }

    #[zbus(property, name = "supportsCalibrationMatrix")]
    fn supports_calibration_matrix(&self) -> bool {
        false
    }

    #[zbus(property, name = "defaultCalibrationMatrix")]
    fn default_calibration_matrix(&self) -> &str {
        ""
    }

    #[zbus(property, name = "supportsLeftHanded")]
    fn supports_left_handed(&self) -> bool {
        self.is_pointer
    }

    #[zbus(property, name = "leftHandedEnabledByDefault")]
    fn left_handed_enabled_by_default(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsDisableEventsOnExternalMouse")]
    fn supports_disable_events_on_external_mouse(&self) -> bool {
        false
    }

    #[zbus(property, name = "disableEventsOnExternalMouseEnabledByDefault")]
    fn disable_events_on_external_mouse_enabled_by_default(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsDisableWhileTyping")]
    fn supports_disable_while_typing(&self) -> bool {
        false
    }

    #[zbus(property, name = "disableWhileTypingEnabledByDefault")]
    fn disable_while_typing_enabled_by_default(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsPointerAcceleration")]
    fn supports_pointer_acceleration(&self) -> bool {
        self.is_pointer
    }

    #[zbus(property, name = "defaultPointerAcceleration")]
    fn default_pointer_acceleration(&self) -> f64 {
        0.0
    }

    #[zbus(property, name = "supportsPointerAccelerationProfileFlat")]
    fn supports_pointer_acceleration_profile_flat(&self) -> bool {
        self.is_pointer
    }

    #[zbus(property, name = "defaultPointerAccelerationProfileFlat")]
    fn default_pointer_acceleration_profile_flat(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsPointerAccelerationProfileAdaptive")]
    fn supports_pointer_acceleration_profile_adaptive(&self) -> bool {
        self.is_pointer
    }

    #[zbus(property, name = "defaultPointerAccelerationProfileAdaptive")]
    fn default_pointer_acceleration_profile_adaptive(&self) -> bool {
        true
    }

    #[zbus(property, name = "supportsPointerAccelerationProfileCustom")]
    fn supports_pointer_acceleration_profile_custom(&self) -> bool {
        self.is_pointer
    }

    #[zbus(property, name = "defaultPointerAccelerationProfileCustom")]
    fn default_pointer_acceleration_profile_custom(&self) -> bool {
        false
    }

    #[zbus(property, name = "tapFingerCount")]
    fn tap_finger_count(&self) -> i32 {
        0
    }

    #[zbus(property, name = "tapToClickEnabledByDefault")]
    fn tap_to_click_enabled_by_default(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsLmrTapButtonMap")]
    fn supports_lmr_tap_button_map(&self) -> bool {
        false
    }

    #[zbus(property, name = "lmrTapButtonMapEnabledByDefault")]
    fn lmr_tap_button_map_enabled_by_default(&self) -> bool {
        false
    }

    #[zbus(property, name = "tapAndDragEnabledByDefault")]
    fn tap_and_drag_enabled_by_default(&self) -> bool {
        false
    }

    #[zbus(property, name = "tapDragLockEnabledByDefault")]
    fn tap_drag_lock_enabled_by_default(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsMiddleEmulation")]
    fn supports_middle_emulation(&self) -> bool {
        self.is_pointer
    }

    #[zbus(property, name = "middleEmulationEnabledByDefault")]
    fn middle_emulation_enabled_by_default(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsNaturalScroll")]
    fn supports_natural_scroll(&self) -> bool {
        self.is_pointer
    }

    #[zbus(property, name = "naturalScrollEnabledByDefault")]
    fn natural_scroll_enabled_by_default(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsScrollTwoFinger")]
    fn supports_scroll_two_finger(&self) -> bool {
        false
    }

    #[zbus(property, name = "scrollTwoFingerEnabledByDefault")]
    fn scroll_two_finger_enabled_by_default(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsScrollEdge")]
    fn supports_scroll_edge(&self) -> bool {
        false
    }

    #[zbus(property, name = "scrollEdgeEnabledByDefault")]
    fn scroll_edge_enabled_by_default(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsScrollOnButtonDown")]
    fn supports_scroll_on_button_down(&self) -> bool {
        false
    }

    #[zbus(property, name = "scrollOnButtonDownEnabledByDefault")]
    fn scroll_on_button_down_enabled_by_default(&self) -> bool {
        false
    }

    #[zbus(property, name = "defaultScrollButton")]
    fn default_scroll_button(&self) -> u32 {
        0
    }

    #[zbus(property, name = "switchDevice")]
    fn switch_device(&self) -> bool {
        false
    }

    #[zbus(property, name = "lidSwitch")]
    fn lid_switch(&self) -> bool {
        false
    }

    #[zbus(property, name = "tabletModeSwitch")]
    fn tablet_mode_switch(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsClickMethodAreas")]
    fn supports_click_method_areas(&self) -> bool {
        false
    }

    #[zbus(property, name = "defaultClickMethodAreas")]
    fn default_click_method_areas(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsClickMethodClickfinger")]
    fn supports_click_method_clickfinger(&self) -> bool {
        false
    }

    #[zbus(property, name = "defaultClickMethodClickfinger")]
    fn default_click_method_clickfinger(&self) -> bool {
        false
    }

    #[zbus(property, name = "supportsOutputArea")]
    fn supports_output_area(&self) -> bool {
        false
    }

    #[zbus(property, name = "defaultOutputArea")]
    fn default_output_area(&self) -> (f64, f64, f64, f64) {
        (0.0, 0.0, 0.0, 0.0)
    }

    #[zbus(property, name = "defaultMapToWorkspace")]
    fn default_map_to_workspace(&self) -> bool {
        false
    }

    #[zbus(property, name = "deviceGroupId")]
    fn device_group_id(&self) -> &str {
        ""
    }

    #[zbus(property, name = "defaultPressureCurve")]
    fn default_pressure_curve(&self) -> &str {
        ""
    }

    #[zbus(property, name = "tabletPadButtonCount")]
    fn tablet_pad_button_count(&self) -> u32 {
        0
    }

    #[zbus(property, name = "tabletPadDialCount")]
    fn tablet_pad_dial_count(&self) -> u32 {
        0
    }

    #[zbus(property, name = "tabletPadRingCount")]
    fn tablet_pad_ring_count(&self) -> u32 {
        0
    }

    #[zbus(property, name = "tabletPadStripCount")]
    fn tablet_pad_strip_count(&self) -> u32 {
        0
    }

    #[zbus(property, name = "supportsInputArea")]
    fn supports_input_area(&self) -> bool {
        false
    }

    #[zbus(property, name = "defaultInputArea")]
    fn default_input_area(&self) -> (f64, f64, f64, f64) {
        (0.0, 0.0, 0.0, 0.0)
    }

    #[zbus(property, name = "numModes")]
    fn num_modes(&self) -> Vec<u32> {
        vec![]
    }

    #[zbus(property, name = "currentModes")]
    fn current_modes(&self) -> Vec<u32> {
        vec![]
    }

    #[zbus(property, name = "supportsPressureRange")]
    fn supports_pressure_range(&self) -> bool {
        false
    }

    #[zbus(property, name = "defaultPressureRangeMin")]
    fn default_pressure_range_min(&self) -> f64 {
        0.0
    }

    #[zbus(property, name = "defaultPressureRangeMax")]
    fn default_pressure_range_max(&self) -> f64 {
        0.0
    }

    #[zbus(property, name = "supportsRotation")]
    fn supports_rotation(&self) -> bool {
        false
    }

    #[zbus(property, name = "isVirtual")]
    fn is_virtual(&self) -> bool {
        true
    }

    #[zbus(property, name = "isAnonymousInputDevice")]
    fn is_anonymous_input_device(&self) -> bool {
        false
    }

    // ── Readwrite properties ─────────────────────────────────────────────

    #[zbus(property, name = "enabled")]
    fn enabled(&self) -> bool {
        self.enabled
    }

    #[zbus(property, name = "enabled")]
    fn set_enabled(&mut self, val: bool) {
        self.enabled = val;
    }

    #[zbus(property, name = "outputName")]
    fn output_name(&self) -> &str {
        &self.output_name
    }

    #[zbus(property, name = "outputName")]
    fn set_output_name(&mut self, val: String) {
        self.output_name = val;
    }

    #[zbus(property, name = "calibrationMatrix")]
    fn calibration_matrix(&self) -> &str {
        &self.calibration_matrix
    }

    #[zbus(property, name = "calibrationMatrix")]
    fn set_calibration_matrix(&mut self, val: String) {
        self.calibration_matrix = val;
    }

    #[zbus(property, name = "orientationDBus")]
    fn orientation_dbus(&self) -> i32 {
        self.orientation
    }

    #[zbus(property, name = "orientationDBus")]
    fn set_orientation_dbus(&mut self, val: i32) {
        self.orientation = val;
    }

    #[zbus(property, name = "leftHanded")]
    fn left_handed(&self) -> bool {
        self.left_handed
    }

    #[zbus(property, name = "leftHanded")]
    fn set_left_handed(&mut self, val: bool) {
        self.left_handed = val;
    }

    #[zbus(property, name = "disableEventsOnExternalMouse")]
    fn disable_events_on_external_mouse(&self) -> bool {
        self.disable_events_on_external_mouse
    }

    #[zbus(property, name = "disableEventsOnExternalMouse")]
    fn set_disable_events_on_external_mouse(&mut self, val: bool) {
        self.disable_events_on_external_mouse = val;
    }

    #[zbus(property, name = "disableWhileTyping")]
    fn disable_while_typing(&self) -> bool {
        self.disable_while_typing
    }

    #[zbus(property, name = "disableWhileTyping")]
    fn set_disable_while_typing(&mut self, val: bool) {
        self.disable_while_typing = val;
    }

    #[zbus(property, name = "pointerAcceleration")]
    fn pointer_acceleration(&self) -> f64 {
        self.pointer_acceleration
    }

    #[zbus(property, name = "pointerAcceleration")]
    fn set_pointer_acceleration(&mut self, val: f64) {
        self.pointer_acceleration = val;
    }

    #[zbus(property, name = "pointerAccelerationProfileFlat")]
    fn pointer_acceleration_profile_flat(&self) -> bool {
        self.accel_profile_flat
    }

    #[zbus(property, name = "pointerAccelerationProfileFlat")]
    fn set_pointer_acceleration_profile_flat(&mut self, val: bool) {
        self.accel_profile_flat = val;
    }

    #[zbus(property, name = "pointerAccelerationProfileAdaptive")]
    fn pointer_acceleration_profile_adaptive(&self) -> bool {
        self.accel_profile_adaptive
    }

    #[zbus(property, name = "pointerAccelerationProfileAdaptive")]
    fn set_pointer_acceleration_profile_adaptive(&mut self, val: bool) {
        self.accel_profile_adaptive = val;
    }

    #[zbus(property, name = "pointerAccelerationProfileCustom")]
    fn pointer_acceleration_profile_custom(&self) -> bool {
        self.accel_profile_custom
    }

    #[zbus(property, name = "pointerAccelerationProfileCustom")]
    fn set_pointer_acceleration_profile_custom(&mut self, val: bool) {
        self.accel_profile_custom = val;
    }

    #[zbus(property, name = "pointerAccelerationCustomPointsFallback")]
    fn pointer_acceleration_custom_points_fallback(&self) -> &str {
        &self.accel_custom_points_fallback
    }

    #[zbus(property, name = "pointerAccelerationCustomPointsFallback")]
    fn set_pointer_acceleration_custom_points_fallback(&mut self, val: String) {
        self.accel_custom_points_fallback = val;
    }

    #[zbus(property, name = "pointerAccelerationCustomPointsMotion")]
    fn pointer_acceleration_custom_points_motion(&self) -> &str {
        &self.accel_custom_points_motion
    }

    #[zbus(property, name = "pointerAccelerationCustomPointsMotion")]
    fn set_pointer_acceleration_custom_points_motion(&mut self, val: String) {
        self.accel_custom_points_motion = val;
    }

    #[zbus(property, name = "pointerAccelerationCustomPointsScroll")]
    fn pointer_acceleration_custom_points_scroll(&self) -> &str {
        &self.accel_custom_points_scroll
    }

    #[zbus(property, name = "pointerAccelerationCustomPointsScroll")]
    fn set_pointer_acceleration_custom_points_scroll(&mut self, val: String) {
        self.accel_custom_points_scroll = val;
    }

    #[zbus(property, name = "tapToClick")]
    fn tap_to_click(&self) -> bool {
        self.tap_to_click
    }

    #[zbus(property, name = "tapToClick")]
    fn set_tap_to_click(&mut self, val: bool) {
        self.tap_to_click = val;
    }

    #[zbus(property, name = "lmrTapButtonMap")]
    fn lmr_tap_button_map(&self) -> bool {
        self.lmr_tap_button_map
    }

    #[zbus(property, name = "lmrTapButtonMap")]
    fn set_lmr_tap_button_map(&mut self, val: bool) {
        self.lmr_tap_button_map = val;
    }

    #[zbus(property, name = "tapAndDrag")]
    fn tap_and_drag(&self) -> bool {
        self.tap_and_drag
    }

    #[zbus(property, name = "tapAndDrag")]
    fn set_tap_and_drag(&mut self, val: bool) {
        self.tap_and_drag = val;
    }

    #[zbus(property, name = "tapDragLock")]
    fn tap_drag_lock(&self) -> bool {
        self.tap_drag_lock
    }

    #[zbus(property, name = "tapDragLock")]
    fn set_tap_drag_lock(&mut self, val: bool) {
        self.tap_drag_lock = val;
    }

    #[zbus(property, name = "middleEmulation")]
    fn middle_emulation(&self) -> bool {
        self.middle_emulation
    }

    #[zbus(property, name = "middleEmulation")]
    fn set_middle_emulation(&mut self, val: bool) {
        self.middle_emulation = val;
    }

    #[zbus(property, name = "naturalScroll")]
    fn natural_scroll(&self) -> bool {
        self.natural_scroll
    }

    #[zbus(property, name = "naturalScroll")]
    fn set_natural_scroll(&mut self, val: bool) {
        self.natural_scroll = val;
    }

    #[zbus(property, name = "scrollTwoFinger")]
    fn scroll_two_finger(&self) -> bool {
        self.scroll_two_finger
    }

    #[zbus(property, name = "scrollTwoFinger")]
    fn set_scroll_two_finger(&mut self, val: bool) {
        self.scroll_two_finger = val;
    }

    #[zbus(property, name = "scrollEdge")]
    fn scroll_edge(&self) -> bool {
        self.scroll_edge
    }

    #[zbus(property, name = "scrollEdge")]
    fn set_scroll_edge(&mut self, val: bool) {
        self.scroll_edge = val;
    }

    #[zbus(property, name = "scrollOnButtonDown")]
    fn scroll_on_button_down(&self) -> bool {
        self.scroll_on_button_down
    }

    #[zbus(property, name = "scrollOnButtonDown")]
    fn set_scroll_on_button_down(&mut self, val: bool) {
        self.scroll_on_button_down = val;
    }

    #[zbus(property, name = "scrollButton")]
    fn scroll_button(&self) -> u32 {
        self.scroll_button
    }

    #[zbus(property, name = "scrollButton")]
    fn set_scroll_button(&mut self, val: u32) {
        self.scroll_button = val;
    }

    #[zbus(property, name = "scrollFactor")]
    fn scroll_factor(&self) -> f64 {
        self.scroll_factor
    }

    #[zbus(property, name = "scrollFactor")]
    fn set_scroll_factor(&mut self, val: f64) {
        self.scroll_factor = val;
    }

    #[zbus(property, name = "clickMethodAreas")]
    fn click_method_areas(&self) -> bool {
        self.click_method_areas
    }

    #[zbus(property, name = "clickMethodAreas")]
    fn set_click_method_areas(&mut self, val: bool) {
        self.click_method_areas = val;
    }

    #[zbus(property, name = "clickMethodClickfinger")]
    fn click_method_clickfinger(&self) -> bool {
        self.click_method_clickfinger
    }

    #[zbus(property, name = "clickMethodClickfinger")]
    fn set_click_method_clickfinger(&mut self, val: bool) {
        self.click_method_clickfinger = val;
    }

    #[zbus(property, name = "outputArea")]
    fn output_area(&self) -> (f64, f64, f64, f64) {
        self.output_area
    }

    #[zbus(property, name = "outputArea")]
    fn set_output_area(&mut self, val: (f64, f64, f64, f64)) {
        self.output_area = val;
    }

    #[zbus(property, name = "mapToWorkspace")]
    fn map_to_workspace(&self) -> bool {
        self.map_to_workspace
    }

    #[zbus(property, name = "mapToWorkspace")]
    fn set_map_to_workspace(&mut self, val: bool) {
        self.map_to_workspace = val;
    }

    #[zbus(property, name = "pressureCurve")]
    fn pressure_curve(&self) -> &str {
        &self.pressure_curve
    }

    #[zbus(property, name = "pressureCurve")]
    fn set_pressure_curve(&mut self, val: String) {
        self.pressure_curve = val;
    }

    #[zbus(property, name = "inputArea")]
    fn input_area(&self) -> (f64, f64, f64, f64) {
        self.input_area
    }

    #[zbus(property, name = "inputArea")]
    fn set_input_area(&mut self, val: (f64, f64, f64, f64)) {
        self.input_area = val;
    }

    #[zbus(property, name = "pressureRangeMin")]
    fn pressure_range_min(&self) -> f64 {
        self.pressure_range_min
    }

    #[zbus(property, name = "pressureRangeMin")]
    fn set_pressure_range_min(&mut self, val: f64) {
        self.pressure_range_min = val;
    }

    #[zbus(property, name = "pressureRangeMax")]
    fn pressure_range_max(&self) -> f64 {
        self.pressure_range_max
    }

    #[zbus(property, name = "pressureRangeMax")]
    fn set_pressure_range_max(&mut self, val: f64) {
        self.pressure_range_max = val;
    }

    #[zbus(property, name = "tabletToolIsRelative")]
    fn tablet_tool_is_relative(&self) -> bool {
        self.tablet_tool_is_relative
    }

    #[zbus(property, name = "tabletToolIsRelative")]
    fn set_tablet_tool_is_relative(&mut self, val: bool) {
        self.tablet_tool_is_relative = val;
    }
}

/// Manager that lists device sys-names and emits add/remove signals.
pub struct InputDeviceManager {
    pointer_names: Vec<String>,
    keyboard_names: Vec<String>,
}

impl InputDeviceManager {
    pub fn new(pointer_names: Vec<String>, keyboard_names: Vec<String>) -> Self {
        Self {
            pointer_names,
            keyboard_names,
        }
    }
}

#[zbus::interface(name = "org.kde.KWin.InputDeviceManager")]
impl InputDeviceManager {
    #[zbus(property, name = "devicesSysNames")]
    fn devices_sys_names(&self) -> Vec<String> {
        let mut all = self.pointer_names.clone();
        all.extend(self.keyboard_names.clone());
        all
    }

    #[zbus(name = "ListPointers")]
    fn list_pointers(&self) -> Vec<String> {
        self.pointer_names.clone()
    }

    #[zbus(name = "ListKeyboards")]
    fn list_keyboards(&self) -> Vec<String> {
        self.keyboard_names.clone()
    }

    #[zbus(name = "ListTouch")]
    fn list_touch(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(signal)]
    async fn device_added(
        signal_emitter: &zbus::object_server::SignalEmitter<'_>,
        sys_name: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn device_removed(
        signal_emitter: &zbus::object_server::SignalEmitter<'_>,
        sys_name: &str,
    ) -> zbus::Result<()>;
}

/// Register devices and the manager on the given connection.
/// The caller is expected to already own `org.kde.KWin` on this connection.
pub async fn register_devices(
    conn: &zbus::Connection,
    devices: Vec<InputDevice>,
) -> Result<(), zbus::Error> {
    let mut pointer_names = Vec::new();
    let mut keyboard_names = Vec::new();
    for device in &devices {
        if device.is_pointer {
            pointer_names.push(device.sys_name.clone());
        }
        if device.is_keyboard {
            keyboard_names.push(device.sys_name.clone());
        }
    }
    for device in devices {
        let path = format!("/org/kde/KWin/InputDevice/{}", device.sys_name);
        conn.object_server().at(path, device).await?;
    }
    conn.object_server()
        .at(
            "/org/kde/KWin/InputDevice",
            InputDeviceManager::new(pointer_names, keyboard_names),
        )
        .await?;
    Ok(())
}

// Application-side receipts for paced keyboard input. EIS acknowledgement
// confirms compositor processing; AT-SPI independently confirms the field text.
// A loaded host answers AT-SPI queries slowly (the reports that raised this
// show memory pressure), and that is slowness, not an unobservable field.
const TEXT_DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Reading the focused field did not finish in time. The field may be perfectly
/// readable; the host or session was too slow to say.
#[derive(Debug)]
pub struct TextDiscoveryTimedOut(pub std::time::Duration);

impl std::fmt::Display for TextDiscoveryTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "focused text discovery timed out after {:?}", self.0)
    }
}

impl std::error::Error for TextDiscoveryTimedOut {}
const TEXT_DELIVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
// When two browser windows share a title and bounds, AT-SPI cannot reliably
// identify the active one; do not spend the full mismatch timeout on stale text.
const TEXT_AMBIGUOUS_WINDOW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const TEXT_DELIVERY_POLL: std::time::Duration = std::time::Duration::from_millis(50);
const TEXT_DISCOVERY_MAX_NODES: usize = 5000;
/// A rich-text editor has about one node with text per line, so this is a
/// message of many thousand lines (#1077).
const TEXT_RICH_SNAPSHOT_MAX_NODES: usize = 20_000;
/// Nodes read at the same time. The application answers the calls one after the
/// other but need not wait for the next.
const TEXT_RICH_SNAPSHOT_READS: usize = 64;
/// The same before the input, which waits for it. The number of elements decides
/// whether a field is read, so that a busy machine gives the same result (#1077).
const TEXT_RICH_SNAPSHOT_MAX_NODES_BEFORE: usize = 5_000;
/// Ends the read before the input when the application stops answering.
const TEXT_RICH_SNAPSHOT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const TEXT_SNAPSHOT_MAX_CHARS: i32 = 262_144;
const TEXT_SNAPSHOT_MAX_CHARS_USIZE: usize = 262_144;
const TEXT_WINDOW_BOUNDS_TOLERANCE: f64 = 2.0;
const EMBEDDED_OBJECT_CHARACTER: char = '\u{fffc}';

// A reformatted result still has to account for every submitted character.
fn reformatted_text(expected: &str, observed: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    if expected.eq_ignore_ascii_case(observed) {
        return true;
    }
    // Phone masks can add separators. Preserve all submitted digits in order
    // and never discard meaningful punctuation from an email or a number.
    expected.len() >= 7
        && expected.bytes().all(|b| b.is_ascii_digit())
        && !observed.trim_start().starts_with('-')
        && observed.matches('.').count() != 1
        && observed
            .bytes()
            .all(|b| b.is_ascii_digit() || b" ().-".contains(&b))
        && observed
            .bytes()
            .filter(u8::is_ascii_digit)
            .eq(expected.bytes())
}

// AT-SPI represents some inline rich-text objects with U+FFFC. Ignore that
// placeholder in text comparisons; the object's text may be exposed by children.
fn normalize_accessible_text(text: &str) -> String {
    text.chars()
        .filter(|character| *character != EMBEDDED_OBJECT_CHARACTER)
        .collect()
}

/// What of a text a rich-text editor keeps: everything but its white space. A
/// line break is an element there and in no text, and a page drops, joins or
/// replaces spaces (#1077).
fn rich_text_content(text: &str) -> String {
    text.chars()
        .filter(|character| {
            !character.is_whitespace()
                && !matches!(
                    *character,
                    EMBEDDED_OBJECT_CHARACTER | '\u{200b}' | '\u{feff}'
                )
        })
        .collect()
}

// Rich math editors can expose only cursor padding through AT-SPI (#1027).
// Padding never proves that any particular character was entered.
fn math_padding(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c == '\u{2000}')
}

/// Whether `after` is `before` with `inserted` added at one position. The
/// candidate positions are those where `before`'s prefix and suffix both
/// survive in `after`; a typing receipt then needs the inserted text there.
fn is_insertion(before: &str, after: &str, inserted: &str) -> bool {
    if after.len() != before.len() + inserted.len() {
        return false;
    }
    let (before_bytes, after_bytes) = (before.as_bytes(), after.as_bytes());
    let prefix = before_bytes
        .iter()
        .zip(after_bytes)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = before_bytes
        .iter()
        .rev()
        .zip(after_bytes.iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    // after[..index] == before[..index] needs index <= prefix, and
    // after[index + len..] == before[index..] needs index >= len - suffix.
    let shift = inserted.len();
    (before.len().saturating_sub(suffix)..=prefix.min(before.len()))
        .filter(|&index| before.is_char_boundary(index))
        .any(|index| after.get(index..index + shift) == Some(inserted))
}

/// The number `after` spells when it differs from the number `before` spells.
/// A value that input does not change cannot show that the input arrived.
fn changed_number(before: &str, after: &str) -> Option<f64> {
    let number = after
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())?;
    (before.trim().parse::<f64>().ok() != Some(number)).then_some(number)
}

fn normalize_accessible_offset(text: &str, offset: usize) -> usize {
    text.chars()
        .take(offset)
        .filter(|character| *character != EMBEDDED_OBJECT_CHARACTER)
        .count()
}

struct DescendantTextSnapshot {
    /// Calls to the application this read took.
    calls: usize,
    /// The `rich_text_content` of the whole field.
    text: String,
    normalized_node_texts: std::collections::HashMap<String, String>,
    has_embedded_object: bool,
}

/// Reading the field again does not make it smaller.
#[derive(Debug)]
struct RichTextTooLarge {
    max_nodes: usize,
}

impl std::fmt::Display for RichTextTooLarge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the field has more than {} elements or {TEXT_SNAPSHOT_MAX_CHARS} characters",
            self.max_nodes
        )
    }
}

impl std::error::Error for RichTextTooLarge {}

/// One node below a rich-text field: its text, the children that hold text of
/// their own, in order, and the calls this took. A node's text has U+FFFC in the place of each such
/// child, so without one it is complete and nothing below it is read. The calls
/// are made directly: an editor has thousands of nodes, and a proxy for each
/// would ask for its interfaces and properties first.
async fn rich_text_node(
    object: atspi::ObjectRefOwned,
    bus: &zbus::Connection,
) -> anyhow::Result<(String, String, Vec<atspi::ObjectRefOwned>, usize)> {
    let name = object
        .name_as_str()
        .ok_or_else(|| anyhow::anyhow!("a rich-text descendant has no bus name"))?;
    let path = object.path_as_str();
    let text: String = match bus
        .call_method(
            Some(name),
            path,
            Some("org.a11y.atspi.Text"),
            "GetText",
            &(0i32, -1i32),
        )
        .await
    {
        Ok(reply) => reply.body().deserialize()?,
        // A node without text, such as a list or an image.
        Err(zbus::Error::MethodError(..)) => String::new(),
        Err(error) => return Err(error.into()),
    };
    if !text.is_empty() && !text.contains(EMBEDDED_OBJECT_CHARACTER) {
        return Ok((path.to_owned(), text, Vec::new(), 1));
    }
    let children = bus
        .call_method(
            Some(name),
            path,
            Some("org.a11y.atspi.Accessible"),
            "GetChildren",
            &(),
        )
        .await?
        .body()
        .deserialize()?;
    Ok((path.to_owned(), text, children, 2))
}

/// The text below a rich-text field, in document order. The tree is read one
/// level at a time, all nodes of a level together.
async fn descendant_text_snapshot(
    object: &atspi::ObjectRefOwned,
    bus: &zbus::Connection,
    max_nodes: usize,
) -> anyhow::Result<DescendantTextSnapshot> {
    use atspi::proxy::accessible::ObjectRefExt;
    use futures::{StreamExt, TryStreamExt};

    let mut level = object
        .as_accessible_proxy(bus)
        .await?
        .get_children()
        .await?;
    let top = level.len();
    let mut calls = 1;
    // Each node's path and text, with where its children start and how many
    // there are: a level's nodes follow each other in document order.
    let mut nodes: Vec<(String, String, std::ops::Range<usize>)> = Vec::new();
    while !level.is_empty() {
        let read_before = nodes.len();
        if read_before + level.len() > max_nodes {
            return Err(RichTextTooLarge { max_nodes }.into());
        }
        let read: Vec<_> = futures::stream::iter(level)
            .map(|object| rich_text_node(object, bus))
            .buffered(TEXT_RICH_SNAPSHOT_READS)
            .try_collect()
            .await?;
        level = Vec::new();
        let next = read_before + read.len();
        for (path, text, children, taken) in read {
            calls += taken;
            let first = next + level.len();
            nodes.push((path, text, first..first + children.len()));
            level.extend(children);
        }
    }

    let mut snapshot = DescendantTextSnapshot {
        calls,
        text: String::new(),
        normalized_node_texts: std::collections::HashMap::with_capacity(nodes.len()),
        has_embedded_object: false,
    };
    let mut text_characters: usize = 0;
    let mut stack: Vec<usize> = (0..top).rev().collect();
    while let Some((path, text, children)) = stack.pop().and_then(|index| nodes.get(index)) {
        snapshot.has_embedded_object |= text.contains(EMBEDDED_OBJECT_CHARACTER);
        let normalized = normalize_accessible_text(text);
        if children.is_empty() {
            text_characters = text_characters.saturating_add(text.chars().count());
            if text_characters > TEXT_SNAPSHOT_MAX_CHARS_USIZE {
                return Err(RichTextTooLarge { max_nodes }.into());
            }
            snapshot.text.push_str(&rich_text_content(text));
        }
        snapshot
            .normalized_node_texts
            .insert(path.clone(), normalized);
        stack.extend(children.clone().rev());
    }
    Ok(snapshot)
}

/// The focused, editable, showing field under `point` inside `container`, found
/// by hit-testing instead of walking everything below it. Providers differ in
/// whether a hit test returns the deepest node or a direct child, so it is
/// repeated until it stops changing.
async fn focused_editable_at(
    bus: &zbus::Connection,
    container: &atspi::proxy::accessible::AccessibleProxy<'_>,
    point: [f64; 2],
) -> Option<atspi::ObjectRefOwned> {
    use atspi::proxy::accessible::ObjectRefExt;
    use atspi::proxy::proxy_ext::ProxyExt;
    const MAX_HIT_TESTS: usize = 8;
    #[expect(clippy::as_conversions, reason = "AT-SPI hit tests take whole pixels")]
    let (x, y) = (point[0].round() as i32, point[1].round() as i32);
    let identity = |object: &atspi::ObjectRefOwned| {
        (
            object.name().map(ToString::to_string),
            object.path().to_string(),
        )
    };
    let mut current = container
        .proxies()
        .await
        .ok()?
        .component()
        .await
        .ok()?
        .get_accessible_at_point(x, y, atspi::CoordType::Screen)
        .await
        .ok()?;
    for _ in 0..MAX_HIT_TESTS {
        // The proxy borrows `current`, so it lives in this block and only owned
        // values leave it.
        let (is_target, next) = {
            let proxy = current.as_accessible_proxy(bus).await.ok()?;
            let states = proxy.get_state().await.ok()?;
            let is_target = states.contains(atspi::State::Focused)
                && states.contains(atspi::State::Editable)
                && states.contains(atspi::State::Showing);
            let next = if is_target {
                None
            } else {
                Some(
                    proxy
                        .proxies()
                        .await
                        .ok()?
                        .component()
                        .await
                        .ok()?
                        .get_accessible_at_point(x, y, atspi::CoordType::Screen)
                        .await
                        .ok()?,
                )
            };
            (is_target, next)
        };
        if is_target {
            return Some(current);
        }
        let next = next?;
        if identity(&next) == identity(&current) {
            return None;
        }
        current = next;
    }
    None
}

pub struct TextReceipt {
    bus: zbus::Connection,
    object: atspi::ObjectRefOwned,
    expected: String,
    // For a number input whose number the input changes: the number it should
    // then hold, which its Value interface reports apart from its text.
    expected_number: Option<f64>,
    // The field's text before typing, and whether a selection (not just a caret)
    // was there to be replaced.
    before: String,
    selection_replaced: bool,
    // The typed text alone, for editors whose descendants also hold text that
    // was there before typing, such as a mention chip.
    input: String,
    ambiguous_frame: bool,
    blank_line_replacement: Option<String>,
    placeholder_replacement: Option<String>,
    browser_toolbar: bool,
    initial_descendant_snapshot: Option<DescendantTextSnapshot>,
    initial_descendant_snapshot_error: Option<String>,
}

#[derive(serde::Serialize)]
pub struct TextDelivery {
    pub status: &'static str,
    pub method: &'static str,
    pub compositor_acknowledged: bool,
    pub expected_field_characters: Option<usize>,
    pub observed_field_characters: Option<usize>,
    pub warning: Option<String>,
    /// The field's text as last read, for the caller's result; not serialized.
    #[serde(skip)]
    pub observed_text: Option<String>,
    #[serde(skip)]
    pub field_reads: FieldReads,
}

/// What the check of a rich-text field after input took, for the server's log.
/// Unlike its time, this does not depend on how busy the machine is.
#[derive(Clone, Copy, Default)]
pub struct FieldReads {
    /// How often the elements of the field were read.
    pub reads: usize,
    /// Calls to the application in the last complete read.
    pub calls: usize,
}

/// A window title as its reports compare: without the characters KWin leaves
/// out of a caption, and with each run of whitespace as one space. The caption
/// of a Wayland window lacks a U+FEFF its title starts with, and that of an X11
/// window lacks every character of Unicode's category Other (control, format,
/// private use, unassigned), while the page and accessibility report them
/// (#1068). A title of nothing else stays as it is: it is not an empty one.
pub fn caption_text(text: &str) -> String {
    use icu_properties::{
        CodePointMapData,
        props::{GeneralCategory, GeneralCategoryGroup},
    };
    let collapse = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let categories = CodePointMapData::<GeneralCategory>::new();
    let printed: String = text
        .chars()
        .filter(|character| {
            character.is_whitespace()
                || !GeneralCategoryGroup::Other.contains(categories.get(*character))
        })
        .collect();
    let printed = collapse(&printed);
    if printed.is_empty() {
        collapse(text)
    } else {
        printed
    }
}

/// `caption` without the U+FFFD that KWin shows at its end when Chrome cut a long
/// title inside a character (#1072). A caption of nothing else stays as it is.
pub fn uncut_caption(caption: &str) -> &str {
    let whole = caption.trim_end_matches([char::REPLACEMENT_CHARACTER, ' ']);
    if whole.is_empty() { caption } else { whole }
}

/// Whether an accessibility frame name starts with a KWin window caption.
/// The two can space the same caption differently (Okular's frame is named
/// "doc.pdf  — Okular" with two spaces), and KWin leaves characters out, so
/// they compare as `caption_text`.
/// Chromium also inserts tab status segments between the page title and the
/// application name ("page - Network error - Google Chrome", "page - Audio
/// playing - Google Chrome") that KWin's caption lacks, so a frame name that
/// keeps the caption's page title and ends its application segment matches too.
pub fn caption_starts_with(name: &str, caption: &str) -> bool {
    const SEGMENT_SEPARATOR: &str = " - ";
    let (name, caption) = (caption_text(name), caption_text(caption));
    if name.starts_with(uncut_caption(&caption)) {
        return true;
    }
    let Some((page, application)) = caption.rsplit_once(SEGMENT_SEPARATOR) else {
        return false;
    };
    name.strip_prefix(page)
        .and_then(|rest| rest.strip_prefix(SEGMENT_SEPARATOR))
        .is_some_and(|rest| {
            rest.split(SEGMENT_SEPARATOR)
                .any(|segment| segment.starts_with(application))
        })
}

/// Accessibility shows keyboard focus on a control that is not editable text.
#[derive(Debug)]
pub struct FocusNotEditable(pub String);

impl std::fmt::Display for FocusNotEditable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "keyboard focus is on {}, not an editable field", self.0)
    }
}

impl std::error::Error for FocusNotEditable {}

/// The windows of the application a focused terminal belongs to.
#[derive(Clone, Debug)]
pub struct TerminalApplication {
    bus: zbus::Connection,
    application: atspi::ObjectRefOwned,
}

impl TerminalApplication {
    async fn of(
        bus: &zbus::Connection,
        terminal: &atspi::proxy::accessible::AccessibleProxy<'_>,
    ) -> Option<Self> {
        Some(Self {
            bus: bus.clone(),
            application: terminal.get_application().await.ok()?,
        })
    }

    /// How many dialogs the application has open. It answers when it is done
    /// with the input it is handling.
    pub async fn dialogs(&self) -> anyhow::Result<usize> {
        use atspi::proxy::accessible::ObjectRefExt;
        let application = self.application.as_accessible_proxy(&self.bus).await?;
        let mut dialogs = 0;
        for window in application.get_children().await? {
            let role = window
                .as_accessible_proxy(&self.bus)
                .await?
                .get_role()
                .await?;
            dialogs += usize::from(matches!(role, atspi::Role::Dialog | atspi::Role::Alert));
        }
        Ok(dialogs)
    }
}

/// Keyboard focus is on a terminal. What it shows is no proof of input: it may
/// not echo, it can print by itself, and Konsole's accessible text can end before
/// the last line does (#1111).
#[derive(Debug, Default)]
pub struct TerminalFocus(pub Option<TerminalApplication>);

impl std::fmt::Display for TerminalFocus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the focused control is a terminal, which AT-SPI cannot read back"
        )
    }
}

impl std::error::Error for TerminalFocus {}

/// Accessibility shows no focused control at all in the window: the window's
/// toolkit publishes nothing (Chrome's GTK file chooser), or focus is nowhere.
#[derive(Debug)]
pub struct NoAccessibleFocus;

impl std::fmt::Display for NoAccessibleFocus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the active window exposes no focused editable text through accessibility"
        )
    }
}

impl std::error::Error for NoAccessibleFocus {}

/// Keyboard focus is on an editable control whose text accessibility could not
/// read, so keys can be sent to it but the result cannot be read back.
#[derive(Debug)]
pub struct UnreadableFocus {
    control: String,
    reason: String,
}

impl std::fmt::Display for UnreadableFocus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "keyboard focus is on {}, an editable field whose text accessibility could not read ({})",
            self.control, self.reason
        )
    }
}

impl std::error::Error for UnreadableFocus {}

/// The active window a receipt is bound to, as KWin reports it.
#[derive(Clone, Copy)]
pub struct TextWindow<'a> {
    pub title: &'a str,
    /// The client area: x, y, width, height.
    pub bounds: [f64; 4],
    /// The process that owns the window, when KWin reported one.
    pub pid: Option<u32>,
}

/// The process behind an accessibility bus name, as the bus daemon sees it.
async fn bus_name_pid(bus: &zbus::Connection, name: &str) -> Option<u32> {
    bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetConnectionUnixProcessID",
        &(name,),
    )
    .await
    .ok()?
    .body()
    .deserialize::<u32>()
    .ok()
}

/// Whether an accessibility frame covers the window's client area.
async fn frame_covers(
    frame: &atspi::proxy::accessible::AccessibleProxy<'_>,
    bounds: [f64; 4],
) -> anyhow::Result<bool> {
    use atspi::proxy::proxy_ext::ProxyExt;
    let (x, y, w, h) = frame
        .proxies()
        .await?
        .component()
        .await?
        .get_extents(atspi::CoordType::Screen)
        .await?;
    Ok([x, y, w, h]
        .into_iter()
        .zip(bounds)
        .all(|(actual, expected)| {
            (f64::from(actual) - expected).abs() <= TEXT_WINDOW_BOUNDS_TOLERANCE
        }))
}

/// A focused control as a refusal or a warning names it: role, name and place.
async fn describe_control(node: &atspi::proxy::accessible::AccessibleProxy<'_>) -> String {
    use atspi::proxy::proxy_ext::ProxyExt;
    let bounds = match node.proxies().await {
        Ok(proxies) => match proxies.component().await {
            Ok(component) => component.get_extents(atspi::CoordType::Screen).await.ok(),
            Err(_) => None,
        },
        Err(_) => None,
    };
    format!(
        "{} \"{}\"{}",
        node.get_role_name().await.unwrap_or_default(),
        node.name().await.unwrap_or_default(),
        bounds
            .map(|(x, y, w, h)| format!(" at screen ({x},{y} {w}x{h})"))
            .unwrap_or_default(),
    )
}

impl TextDelivery {
    fn ambiguous_window(expected_count: usize, observed_count: Option<usize>) -> Self {
        Self {
            status: "unverified",
            method: "atspi_ambiguous_window",
            compositor_acknowledged: true,
            expected_field_characters: Some(expected_count),
            observed_field_characters: observed_count,
            observed_text: None,
            field_reads: FieldReads::default(),
            warning: Some(
                "KWin acknowledged the keys, but multiple accessibility windows match the active window's title and bounds. AT-SPI may have read a stale focused field in another window; expected/observed counts may therefore describe that field, not the active one. Inspect the active field before retrying; typing again can duplicate text.".to_owned(),
            ),
        }
    }

    pub fn verification_context(&self) -> Option<serde_json::Value> {
        (self.method == "atspi_focused_text").then(|| {
            serde_json::json!({
                "observed_count_source": "focused_atspi_text",
                "observed_count_unit": "unicode_scalar_values",
                "observed_count_normalization": "none",
                "comparison_normalization": "remove_u_fffc_only",
                "application_specific_normalization": false,
            })
        })
    }

    pub fn verification_timed_out(timeout: std::time::Duration) -> Self {
        let mut delivery = Self::unavailable(format!(
            "the complete post-acknowledgment verification phase exceeded {} seconds",
            timeout.as_secs(),
        ));
        delivery.method = "atspi_verification_timeout";
        delivery
    }

    /// No characters were submitted, and focus is on a control that is not
    /// editable text. Non-editable focus alone cannot prove sent keys missed
    /// the active application.
    pub fn not_in_field(focus: &FocusNotEditable) -> Self {
        Self {
            status: "not_in_field",
            method: "atspi_focus",
            compositor_acknowledged: true,
            expected_field_characters: None,
            observed_field_characters: None,
            observed_text: None,
            field_reads: FieldReads::default(),
            warning: Some(format!(
                "{focus}, so the text did not go into a field. Click the field first (a disabled field cannot take focus), then type again."
            )),
        }
    }

    /// Keys were acknowledged while focus was on a terminal. The terminal's
    /// output is the only evidence of delivery, so this is never a rejection.
    pub fn terminal_unverified() -> Self {
        Self {
            status: "unverified",
            method: "terminal",
            compositor_acknowledged: true,
            expected_field_characters: None,
            observed_field_characters: None,
            observed_text: None,
            field_reads: FieldReads::default(),
            warning: Some(
                "KWin acknowledged the key events, but the focused terminal's text cannot be read through AT-SPI, so it was not verified. Inspect the terminal output with a screenshot before sending or retrying; retyping can run the command again.".to_owned(),
            ),
        }
    }

    /// Classifies a field that could not be read before typing. `before` is the
    /// pre-typing error and `after` is the read taken with no new input.
    /// `not_in_field` is only reported when no characters were submitted.
    pub fn unreadable_field_delivery(
        submitted: usize,
        before: &anyhow::Error,
        after: &anyhow::Error,
    ) -> Self {
        if before.is::<TerminalFocus>() || after.is::<TerminalFocus>() {
            return Self::terminal_unverified();
        }
        let focus = after
            .downcast_ref::<FocusNotEditable>()
            .or_else(|| before.downcast_ref::<FocusNotEditable>());
        match focus {
            Some(focus) if submitted == 0 => Self::not_in_field(focus),
            Some(focus) => Self::unavailable(format!(
                "{focus}; {submitted} submitted character key events may have reached the active application"
            )),
            None => Self::unavailable(after.to_string()),
        }
    }

    pub fn unavailable(reason: String) -> Self {
        Self {
            status: "unverified",
            method: "eis_roundtrip",
            compositor_acknowledged: true,
            expected_field_characters: None,
            observed_field_characters: None,
            observed_text: None,
            field_reads: FieldReads::default(),
            warning: Some(format!(
                "KWin acknowledged all key events, but field text could not be verified: {reason}. Inspect the field before sending or retrying; retyping can duplicate text."
            )),
        }
    }

    /// For a caller that checks the field itself.
    pub fn not_requested() -> Self {
        Self::unavailable("field read-back was disabled by the caller".to_owned())
    }

    fn rich_text_unavailable(
        expected_count: usize,
        observed_count: Option<usize>,
        last_snapshot_error: Option<&str>,
    ) -> Self {
        let warning = match last_snapshot_error {
            Some(error) => format!(
                "KWin acknowledged all key events, but AT-SPI did not expose a complete value for the focused rich-text editor. A descendant snapshot failed: {error}. Inspect the field before sending or retrying; do not retype blindly."
            ),
            None => "KWin acknowledged all key events, but AT-SPI did not expose a complete value for the focused rich-text editor. Inspect the field before sending or retrying; do not retype blindly.".to_owned(),
        };
        Self {
            status: "unverified",
            method: "atspi_rich_text",
            compositor_acknowledged: true,
            expected_field_characters: Some(expected_count),
            observed_field_characters: observed_count,
            observed_text: None,
            field_reads: FieldReads::default(),
            warning: Some(warning),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ProtectedFocus;

impl std::fmt::Display for ProtectedFocus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the focused input is protected")
    }
}
impl std::error::Error for ProtectedFocus {}

#[derive(Debug)]
pub(crate) enum TextFocusError {
    Changed,
    WindowChanged,
    BrowserContextChanged,
    QueryFailed(String),
    QueryTimedOut,
}
impl TextFocusError {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::Changed | Self::WindowChanged | Self::BrowserContextChanged => "target_changed",
            Self::QueryFailed(_) | Self::QueryTimedOut => "target_unverifiable",
        }
    }
}
impl std::fmt::Display for TextFocusError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Changed => {
                formatter.write_str("the original editable target lost focus or visibility")
            }
            Self::WindowChanged => formatter.write_str("the active window changed while typing"),
            Self::BrowserContextChanged => formatter
                .write_str("the active browser page or window caption changed while typing"),
            Self::QueryFailed(detail) => write!(
                formatter,
                "the original typing target could not be checked: {detail}"
            ),
            Self::QueryTimedOut => formatter
                .write_str("the original typing target did not answer its bounded focus check"),
        }
    }
}
impl std::error::Error for TextFocusError {}

impl TextReceipt {
    pub(crate) fn is_padded_editor(&self) -> bool {
        math_padding(&self.before)
    }

    // Some equation widgets briefly blur while rebuilding their display.
    // No key can be sent during the wait. Never follow focus to a different
    // node, even one with the same role or label.
    pub(crate) async fn wait_for_editor(&self) -> Result<(), TextFocusError> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(400);
        loop {
            match self.check_focus().await {
                Err(TextFocusError::Changed) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                result => return result,
            }
        }
    }

    pub(crate) async fn check_focus(&self) -> Result<(), TextFocusError> {
        let query = async {
            let name = self
                .object
                .name()
                .ok_or_else(|| anyhow::anyhow!("target has no bus name"))?;
            let accessible = atspi::proxy::accessible::AccessibleProxy::builder(&self.bus)
                .destination(name.to_string())?
                .path(self.object.path().to_string())?
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await?;
            let states = accessible.get_state().await?;
            Ok::<_, anyhow::Error>(
                states.contains(atspi::State::Focused) && states.contains(atspi::State::Showing),
            )
        };
        match tokio::time::timeout(std::time::Duration::from_millis(250), query).await {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(TextFocusError::Changed),
            Ok(Err(error)) => Err(TextFocusError::QueryFailed(error.to_string())),
            Err(_) => Err(TextFocusError::QueryTimedOut),
        }
    }
    /// `check_focus`, repeating a timed-out query once: a stall of this
    /// process can expire the timer of a query the target answered promptly.
    pub(crate) async fn recheck_focus(&self) -> Result<(), TextFocusError> {
        keep_checking(|| self.check_focus()).await
    }
    pub(crate) async fn watch_focus(&self) -> TextFocusError {
        let mut ticks = tokio::time::interval(std::time::Duration::from_millis(50));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            if let Err(error) = self.recheck_focus().await {
                return error;
            }
        }
    }
}

/// How long a focus or window check may go unanswered before typing stops. A
/// loaded host can delay AT-SPI and KWin replies by seconds; that alone is not
/// evidence that focus moved, and a moved focus is reported at once.
pub(crate) const FOCUS_UNANSWERED_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Run `check` until it answers: a change is returned at once, while a timed
/// out or failed query is repeated until `FOCUS_UNANSWERED_LIMIT` passes.
pub(crate) async fn keep_checking<F, Fut>(mut check: F) -> Result<(), TextFocusError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), TextFocusError>>,
{
    let deadline = tokio::time::Instant::now() + FOCUS_UNANSWERED_LIMIT;
    loop {
        match check().await {
            Err(TextFocusError::QueryTimedOut | TextFocusError::QueryFailed(_))
                if tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            result => return result,
        }
    }
}

impl TextReceipt {
    /// `pointer` is the cursor's screen position: typing usually follows a click, so
    /// the focused field is looked for there before the whole page is walked.
    pub async fn capture(
        address: &str,
        window: TextWindow<'_>,
        pointer: Option<[f64; 2]>,
        input: &str,
    ) -> anyhow::Result<Self> {
        if input.contains(['\t', '\n']) {
            anyhow::bail!("Tab or Return may change focus or submit the field");
        }
        Self::capture_paste(address, window, pointer, input).await
    }

    pub async fn capture_paste(
        address: &str,
        window: TextWindow<'_>,
        pointer: Option<[f64; 2]>,
        input: &str,
    ) -> anyhow::Result<Self> {
        Self::capture_within(TEXT_DISCOVERY_TIMEOUT, address, window, pointer, input).await
    }

    async fn capture_within(
        timeout: std::time::Duration,
        address: &str,
        window: TextWindow<'_>,
        pointer: Option<[f64; 2]>,
        input: &str,
    ) -> anyhow::Result<Self> {
        if window.title.is_empty() {
            anyhow::bail!("there is no active window");
        }
        let mut receipt =
            tokio::time::timeout(timeout, Self::discover(address, window, pointer, input))
                .await
                .map_err(|_| TextDiscoveryTimedOut(timeout))??;
        receipt.read_descendants().await;
        Ok(receipt)
    }

    /// Reads what the elements of the field hold before the input. It has a time
    /// of its own: finding the field must not use it up, nor the other way round.
    async fn read_descendants(&mut self) {
        let read = tokio::time::timeout(
            TEXT_RICH_SNAPSHOT_TIMEOUT,
            descendant_text_snapshot(&self.object, &self.bus, TEXT_RICH_SNAPSHOT_MAX_NODES_BEFORE),
        )
        .await;
        match read {
            Ok(Ok(snapshot)) => self.initial_descendant_snapshot = Some(snapshot),
            Ok(Err(error)) => self.initial_descendant_snapshot_error = Some(error.to_string()),
            Err(_) => {
                self.initial_descendant_snapshot_error = Some(format!(
                    "reading the field's elements before the input took longer than {TEXT_RICH_SNAPSHOT_TIMEOUT:?}"
                ));
            }
        }
    }

    async fn discover(
        address: &str,
        window: TextWindow<'_>,
        pointer: Option<[f64; 2]>,
        input: &str,
    ) -> anyhow::Result<Self> {
        use atspi::proxy::accessible::ObjectRefExt;
        let TextWindow { title, bounds, pid } = window;
        let bus = zbus::connection::Builder::address(address)?
            .auth_mechanism(zbus::AuthMechanism::Anonymous)
            .build()
            .await?;
        let root = atspi::proxy::accessible::AccessibleProxy::builder(&bus)
            .destination("org.a11y.atspi.Registry")?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        // Chrome can retain Focused on page editors after Ctrl+L; visit its
        // toolbar before web content so the address bar wins that stale state.
        let prefer_chrome_toolbar_focus = title.to_ascii_lowercase().contains("google chrome");
        let mut visited = 0;
        let mut focus = None;
        for app_object in root.get_children().await? {
            // The registry lists apps that have no usable root yet or are gone as
            // null references; one of those must not hide every other app.
            let Ok(app) = app_object.as_accessible_proxy(&bus).await else {
                continue;
            };
            let mut matching_frames = Vec::new();
            let mut renamed_frames = Vec::new();
            let Ok(frame_objects) = app.get_children().await else {
                continue;
            };
            for frame_object in frame_objects {
                let Ok(frame) = frame_object.as_accessible_proxy(&bus).await else {
                    continue;
                };
                let name = frame.name().await.unwrap_or_default();
                if !caption_starts_with(&name, title) {
                    renamed_frames.push(frame_object);
                    continue;
                }
                // Electron may retain Focused on nodes in several windows with
                // the same caption. Bind the receipt to the active client area.
                if frame_covers(&frame, bounds).await? {
                    matching_frames.push(frame_object);
                }
            }
            // Chrome can name a window's frame after a child widget instead of
            // the window: once its in-page search bar has been used, the frame
            // stays "<search bar title> <page title>" until the page title next
            // changes, and no frame carries the caption. The window is then the
            // frame of the window's own process that covers its client area.
            if matching_frames.is_empty()
                && !renamed_frames.is_empty()
                && let Some(pid) = pid
                && let Some(app_name) = app_object.name()
                && bus_name_pid(&bus, &app_name.to_string()).await == Some(pid)
            {
                for frame_object in renamed_frames {
                    let Ok(frame) = frame_object.as_accessible_proxy(&bus).await else {
                        continue;
                    };
                    if frame_covers(&frame, bounds).await.unwrap_or(false) {
                        matching_frames.push(frame_object);
                    }
                }
            }
            // Chrome does not expose the Active state on its accessibility
            // frames. Two maximized windows on the same URL can have identical
            // captions and bounds; an old frame may still claim Focused.
            let ambiguous_frame = matching_frames.len() > 1;
            for frame_object in matching_frames {
                let frame = frame_object.as_accessible_proxy(&bus).await?;
                let mut stack = frame
                    .get_children()
                    .await?
                    .into_iter()
                    .map(|object| (object, false))
                    .collect::<Vec<_>>();
                if prefer_chrome_toolbar_focus {
                    stack.reverse();
                }
                while let Some((object, inside_web_document)) = stack.pop() {
                    visited += 1;
                    if visited > TEXT_DISCOVERY_MAX_NODES {
                        anyhow::bail!("focused text discovery exceeded its node limit");
                    }
                    let Ok(node) = object.as_accessible_proxy(&bus).await else {
                        continue;
                    };
                    let is_web_document = node.get_role().await? == atspi::Role::DocumentWeb;
                    // A page can hold tens of thousands of nodes, and the walk costs
                    // several D-Bus calls each. The toolbar has been visited by now
                    // (so its focus wins a stale page focus); look under the pointer
                    // for the focused field before descending into the page.
                    if is_web_document
                        && !inside_web_document
                        && let Some(pointer) = pointer
                        && let Some(candidate) = focused_editable_at(&bus, &node, pointer).await
                    {
                        stack.push((candidate, true));
                        continue;
                    }
                    let inside_web_document = inside_web_document || is_web_document;
                    let states = node.get_state().await?;
                    // Konsole's focused terminal does not report Editable. Its
                    // hidden plugin widgets can also report Focused/Showing,
                    // so recognizing the terminal must precede the noneditable
                    // fallback: those widgets do not prove shell input missed.
                    if states.contains(atspi::State::Focused)
                        && states.contains(atspi::State::Showing)
                        && node.get_role().await? == atspi::Role::Terminal
                    {
                        return Err(
                            TerminalFocus(TerminalApplication::of(&bus, &node).await).into()
                        );
                    }
                    if focus.is_none()
                        && states.contains(atspi::State::Focused)
                        && states.contains(atspi::State::Showing)
                        && !states.contains(atspi::State::Editable)
                        && node.get_role().await? != atspi::Role::Terminal
                    {
                        let role = node.get_role().await?;
                        // A text input without the Editable state is read-only or
                        // disabled (a graded answer, a locked field), not a missed click.
                        let input_like = matches!(
                            role,
                            atspi::Role::Entry | atspi::Role::SpinButton | atspi::Role::ComboBox
                        );
                        focus = Some(format!(
                            "{}{}",
                            describe_control(&node).await,
                            if input_like {
                                " (a text input without the Editable state: read-only or disabled)"
                            } else {
                                ""
                            }
                        ));
                    }
                    if states.contains(atspi::State::Focused)
                        && states.contains(atspi::State::Editable)
                        && states.contains(atspi::State::Showing)
                    {
                        let role = node.get_role().await?;
                        if role == atspi::Role::PasswordText {
                            return Err(ProtectedFocus.into());
                        }
                        if role == atspi::Role::Terminal {
                            return Err(
                                TerminalFocus(TerminalApplication::of(&bus, &node).await).into()
                            );
                        }
                        // Focus is on an editable control from here on. A field
                        // that cannot be read (no Text interface, more text than a
                        // snapshot holds, offsets that do not fit) still takes keys.
                        let read = Self::read_focused(
                            &bus,
                            &object,
                            &node,
                            input,
                            ambiguous_frame,
                            prefer_chrome_toolbar_focus && !inside_web_document,
                        )
                        .await;
                        return match read {
                            Ok(receipt) => Ok(receipt),
                            Err(error) => Err(UnreadableFocus {
                                control: describe_control(&node).await,
                                reason: error.to_string(),
                            }
                            .into()),
                        };
                    }
                    let mut children = node.get_children().await?;
                    if prefer_chrome_toolbar_focus {
                        children.reverse();
                    }
                    stack.extend(
                        children
                            .into_iter()
                            .map(|child| (child, inside_web_document)),
                    );
                }
            }
        }
        if let Some(focus) = focus {
            return Err(FocusNotEditable(focus).into());
        }
        Err(NoAccessibleFocus.into())
    }

    /// The focused editable `node` as it is before input: its text, where the
    /// input goes, and the text the field should hold afterwards.
    async fn read_focused(
        bus: &zbus::Connection,
        object: &atspi::ObjectRefOwned,
        node: &atspi::proxy::accessible::AccessibleProxy<'_>,
        input: &str,
        ambiguous_frame: bool,
        browser_toolbar: bool,
    ) -> anyhow::Result<Self> {
        use atspi::proxy::proxy_ext::ProxyExt;
        let text = node.proxies().await?.text().await?;
        let count = text.character_count().await?;
        if !(0..=TEXT_SNAPSHOT_MAX_CHARS).contains(&count) {
            anyhow::bail!("focused field exceeds the text snapshot limit");
        }
        let before = text.get_text(0, -1).await?;
        let initial_blank_line = before == "\n";
        if before.chars().count() != usize::try_from(count)? {
            anyhow::bail!("focused field character offsets do not match its text snapshot");
        }
        // atspi-proxies 0.13 derives "GetNselections" from its
        // Rust spelling; the wire protocol uses "GetNSelections".
        let selections: i32 = text.inner().call("GetNSelections", &()).await?;
        let (start, end) = if selections == 0 {
            let caret = text.caret_offset().await?;
            (caret, caret)
        } else if selections == 1 {
            let (a, b) = text.get_selection(0).await?;
            (a.min(b), a.max(b))
        } else {
            anyhow::bail!("focused field has multiple selections");
        };
        if start < 0 || end < start || end > count {
            anyhow::bail!("focused field supplied invalid insertion offsets");
        }
        let start = normalize_accessible_offset(&before, usize::try_from(start)?);
        let end = normalize_accessible_offset(&before, usize::try_from(end)?);
        let before = normalize_accessible_text(&before);
        let before_count = before.chars().count();
        if start > before_count || end > before_count {
            anyhow::bail!("focused field supplied invalid text insertion offsets");
        }
        // Chromium can expose a rendered placeholder through
        // Text.GetText. Real text can equal that label too, so
        // retain the ordinary expectation and recognize this
        // alternative only as an unverified post-input change.
        let attributes = node.get_attributes().await.unwrap_or_default();
        let accessible_name = node.name().await.unwrap_or_default();
        let placeholder = attributes
            .get("placeholder-text")
            .map(String::as_str)
            .unwrap_or_default();
        let placeholder_replacement = (start == end
            && !before.is_empty()
            && !input.is_empty()
            && (before == normalize_accessible_text(placeholder)
                || before == normalize_accessible_text(&accessible_name)))
        .then(|| input.to_owned());
        let expected: String = before
            .chars()
            .take(start)
            .chain(input.chars())
            .chain(before.chars().skip(end))
            .collect();
        let expected_number = if node.get_role().await? == atspi::Role::SpinButton {
            changed_number(&before, &expected)
        } else {
            None
        };
        let selection_replaced = start != end;
        let prior_text = before.clone();
        // An emptied contenteditable can expose a synthetic newline
        // which the application removes when typing starts. Keep
        // the exact expectation, but distinguish this observable
        // transformation from missing or delayed input.
        let blank_line_replacement =
            (initial_blank_line && start == end && !input.is_empty()).then(|| input.to_owned());
        Ok(Self {
            bus: bus.clone(),
            object: object.clone(),
            expected,
            expected_number,
            before: prior_text,
            selection_replaced,
            input: normalize_accessible_text(input),
            ambiguous_frame,
            blank_line_replacement,
            placeholder_replacement,
            browser_toolbar,
            initial_descendant_snapshot: None,
            initial_descendant_snapshot_error: None,
        })
    }

    /// The field's text before typing, when there was any.
    pub fn prior_text(&self) -> Option<&str> {
        (!self.before.is_empty()).then_some(self.before.as_str())
    }

    /// Whether typing replaces a selection rather than inserting at the caret.
    pub fn selection_replaces_text(&self) -> bool {
        self.selection_replaced
    }

    pub async fn confirm(self) -> TextDelivery {
        let expected_count = self.expected.chars().count();
        let expected_content = rich_text_content(&self.expected);
        let input_content = rich_text_content(&self.input);
        let placeholder_expected_count = self
            .placeholder_replacement
            .as_ref()
            .map(|replacement| replacement.chars().count());
        let initial_descendant_snapshot_error = self.initial_descendant_snapshot_error.clone();
        let mut observed_count = None;
        let mut observed_text: Option<String> = None;
        let mut field_reads = FieldReads::default();
        let mut has_embedded_object = false;
        let mut last_snapshot_error = None;
        let check = async {
            use atspi::proxy::accessible::ObjectRefExt;
            use atspi::proxy::proxy_ext::ProxyExt;
            let node = self.object.as_accessible_proxy(&self.bus).await?;
            let proxies = node.proxies().await?;
            let text = proxies.text().await?;
            let value = match self.expected_number {
                Some(_) => proxies.value().await.ok(),
                None => None,
            };
            let mut poll_count = 0;
            loop {
                let states = node.get_state().await?;
                if !states.contains(atspi::State::Focused)
                    || !states.contains(atspi::State::Showing)
                {
                    anyhow::bail!("the target field lost focus or became hidden");
                }
                let observed = text.get_text(0, -1).await?;
                let normalized_observed = normalize_accessible_text(&observed);
                observed_count = Some(observed.chars().count());
                observed_text = Some(normalized_observed.clone());
                if normalized_observed == self.expected {
                    return Ok::<&'static str, anyhow::Error>("atspi_focused_text");
                }
                if poll_count >= 5 && math_padding(&observed) && !self.input.trim().is_empty() {
                    return Ok("atspi_math_padding");
                }
                if normalized_observed != self.before
                    && !self.ambiguous_frame
                    && reformatted_text(&self.expected, &normalized_observed)
                {
                    return Ok("atspi_reformatted_text");
                }
                // Chrome can leave a number input's text as it was while its
                // value is current. The value then says what the field holds.
                if poll_count % 5 == 4
                    && let Some(value) = &value
                    && let Ok(current) = value.current_value().await
                    && Some(current) == self.expected_number
                {
                    observed_count = Some(expected_count);
                    observed_text = Some(self.expected.clone());
                    return Ok("atspi_value");
                }
                if self
                    .blank_line_replacement
                    .as_ref()
                    .is_some_and(|replacement| replacement == &normalized_observed)
                {
                    return Ok("atspi_transformed_blank_line");
                }
                if self
                    .placeholder_replacement
                    .as_ref()
                    .is_some_and(|replacement| replacement == &normalized_observed)
                {
                    return Ok("atspi_placeholder_transition");
                }
                has_embedded_object |= observed.contains(EMBEDDED_OBJECT_CHARACTER);
                // The text of such a field is in its descendants. What they held
                // before the input is needed to tell that it arrived, so waiting
                // cannot confirm it (#1077).
                if has_embedded_object && self.initial_descendant_snapshot.is_none() {
                    return Ok("atspi_rich_text_unreadable");
                }
                if poll_count == 0 || poll_count % 5 == 4 {
                    field_reads.reads += 1;
                    match descendant_text_snapshot(
                        &self.object,
                        &self.bus,
                        TEXT_RICH_SNAPSHOT_MAX_NODES,
                    )
                    .await
                    {
                        Ok(snapshot) => {
                            field_reads.calls = snapshot.calls;
                            has_embedded_object |= snapshot.has_embedded_object;
                            let changed_descendant_matches =
                                self.initial_descendant_snapshot
                                    .as_ref()
                                    .is_some_and(|initial| {
                                        snapshot.normalized_node_texts.iter().any(
                                            |(path, current)| {
                                                current == &self.expected
                                                    && initial
                                                        .normalized_node_texts
                                                        .get(path)
                                                        .is_some_and(|before| current != before)
                                            },
                                        )
                                    });
                            let joined_text_matches = self
                                .initial_descendant_snapshot
                                .as_ref()
                                .is_some_and(|initial| {
                                    snapshot.text == expected_content
                                        && initial.text != expected_content
                                });
                            // Text already in the editor, such as a mention
                            // chip, stays around the typed text.
                            let joined_text_inserted = !input_content.is_empty()
                                && self.initial_descendant_snapshot.as_ref().is_some_and(
                                    |initial| {
                                        is_insertion(&initial.text, &snapshot.text, &input_content)
                                    },
                                );
                            if changed_descendant_matches
                                || joined_text_matches
                                || joined_text_inserted
                            {
                                // Keep this as the focused node's actual count. The
                                // method identifies descendant-based verification.
                                return Ok("atspi_rich_text");
                            }
                        }
                        Err(error) => {
                            last_snapshot_error = Some(error.to_string());
                            if has_embedded_object && error.is::<RichTextTooLarge>() {
                                return Ok("atspi_rich_text_unreadable");
                            }
                        }
                    }
                }
                poll_count += 1;
                tokio::time::sleep(TEXT_DELIVERY_POLL).await;
            }
        };
        let timeout = if self.ambiguous_frame {
            TEXT_AMBIGUOUS_WINDOW_TIMEOUT
        } else {
            TEXT_DELIVERY_TIMEOUT
        };
        let mut delivery = match tokio::time::timeout(timeout, check).await {
            Ok(Ok("atspi_math_padding")) => TextDelivery::rich_text_unavailable(
                expected_count, observed_count, None,
            ),
            Ok(Ok("atspi_rich_text_unreadable")) => TextDelivery::rich_text_unavailable(
                expected_count,
                observed_count,
                last_snapshot_error
                    .as_deref()
                    .or(initial_descendant_snapshot_error.as_deref()),
            ),
            Ok(Ok(method @ "atspi_transformed_blank_line")) => TextDelivery {
                status: "unverified",
                method,
                compositor_acknowledged: true,
                expected_field_characters: Some(expected_count),
                observed_field_characters: observed_count,
                observed_text: None,
                field_reads: FieldReads::default(),
                warning: Some(
                    "KWin acknowledged all keys and the complete field matches the requested text, but the application replaced its initial blank line. The blank line may have been an empty-editor placeholder; its preservation could not be verified. Inspect the field before sending or retrying; do not retype blindly.".to_owned(),
                ),
            },
            Ok(Ok(method @ "atspi_placeholder_transition")) => TextDelivery {
                status: "unverified",
                method,
                compositor_acknowledged: true,
                expected_field_characters: placeholder_expected_count,
                observed_field_characters: observed_count,
                observed_text: None,
                field_reads: FieldReads::default(),
                warning: Some(
                    "KWin acknowledged all keys and the focused field contains exactly the submitted text. Its initial accessible text matched its placeholder or label, so AT-SPI could not distinguish a placeholder from an existing value that the application replaced. The count excludes that ambiguous initial text. Inspect the field before sending; do not retype blindly.".to_owned(),
                ),
            },
            Ok(Ok(method)) => TextDelivery {
                status: "verified",
                method,
                compositor_acknowledged: true,
                expected_field_characters: Some(expected_count),
                observed_field_characters: observed_count,
                observed_text: None,
                field_reads: FieldReads::default(),
                warning: None,
            },
            Ok(Err(error)) => TextDelivery::unavailable(error.to_string()),
            Err(_) if self.ambiguous_frame => {
                TextDelivery::ambiguous_window(expected_count, observed_count)
            }
            Err(_) if self.browser_toolbar && expected_count > 0 && observed_count == Some(0) => TextDelivery {
                status: "unverified",
                method: "atspi_browser_toolbar",
                compositor_acknowledged: true,
                expected_field_characters: Some(expected_count),
                observed_field_characters: observed_count,
                observed_text: None,
                field_reads: FieldReads::default(),
                warning: Some("KWin acknowledged all keys, but this browser-toolbar field returned an empty accessibility readback. Its application value could not be verified. Inspect the address bar before pressing Enter or retrying; do not retype blindly.".to_owned()),
            },
            Err(_) if has_embedded_object => {
                let snapshot_error = last_snapshot_error
                    .as_deref()
                    .or(initial_descendant_snapshot_error.as_deref());
                TextDelivery::rich_text_unavailable(expected_count, observed_count, snapshot_error)
            }
            Err(_) => {
                let mut warning = "KWin acknowledged the keys, but the focused field did not contain the complete expected text within 10s. Input may still arrive or the application may have transformed it.".to_owned();
                if let Some(error) = last_snapshot_error {
                    warning.push_str(&format!(" The last descendant snapshot failed: {error}."));
                } else if let Some(error) = initial_descendant_snapshot_error {
                    warning.push_str(&format!(
                        " The pre-input descendant snapshot failed: {error}."
                    ));
                }
                warning.push_str(
                    " Inspect the field before sending or retrying; do not retype blindly.",
                );
                TextDelivery {
                    status: "pending_or_mismatched",
                    method: "atspi_focused_text",
                    compositor_acknowledged: true,
                    expected_field_characters: Some(expected_count),
                    observed_field_characters: observed_count,
                    observed_text: None,
                    field_reads: FieldReads::default(),
                    warning: Some(warning),
                }
            }
        };
        delivery.observed_text = observed_text;
        delivery.field_reads = field_reads;
        delivery
    }
}

#[cfg(test)]
mod text_receipt_tests {
    use super::{
        FocusNotEditable, TerminalFocus, TextDelivery, TextFocusError, caption_starts_with,
        caption_text, is_insertion, keep_checking, reformatted_text,
    };

    #[test]
    fn reformatted_receipts_require_all_the_original_text() {
        assert!(reformatted_text("San Diego", "SAN DIEGO"));
        assert!(reformatted_text("6199854021", "(619) 985-4021"));
        assert!(!reformatted_text("6199854021", "(619) 985-402"));
        assert!(!reformatted_text("a.b@example.org", "ab@example.org"));
        assert!(!reformatted_text("123", "-123"));
    }

    #[test]
    fn frame_names_match_captions_regardless_of_whitespace_runs() {
        assert!(caption_starts_with("doc.pdf  — Okular", "doc.pdf — Okular"));
        assert!(caption_starts_with(
            "Issues - Google Chrome - Nate",
            "Issues - Google Chrome"
        ));
        assert!(!caption_starts_with(
            "doc.pdf — Okular",
            "other.pdf — Okular"
        ));
        assert!(!caption_starts_with("doc", "doc.pdf — Okular"));
    }

    #[test]
    fn frame_names_match_captions_that_lack_their_invisible_characters() {
        // #1068: accessibility keeps the U+FEFF that KWin's caption lacks.
        assert!(caption_starts_with(
            "\u{feff}Alpha report - Google Chrome - Profile",
            "Alpha report - Google Chrome"
        ));
        assert!(caption_starts_with(
            "\u{feff}Alpha report - Network error - Google Chrome",
            "Alpha report - Google Chrome"
        ));
        assert!(!caption_starts_with(
            "Alpha report - Google Chrome",
            "\u{feff}"
        ));
        // #1072: the caption of a long title ends inside a character.
        assert!(caption_starts_with(
            &format!("{} - Google Chrome", "\u{6f22}".repeat(1500)),
            &format!("{}\u{fffd}", "\u{6f22}".repeat(1333))
        ));
        assert!(!caption_starts_with(
            "Alpha report - Google Chrome",
            "\u{fffd}"
        ));
    }

    #[test]
    fn caption_text_drops_what_kwin_leaves_out_and_nothing_else() {
        for dropped in [
            '\u{1}',
            '\u{ad}',
            '\u{378}',
            '\u{61c}',
            '\u{200b}',
            '\u{200e}',
            '\u{2060}',
            '\u{e000}',
            '\u{f8ff}',
            '\u{feff}',
            '\u{fffe}',
            '\u{ffff}',
            '\u{e0001}',
        ] {
            assert_eq!(
                caption_text(&format!("{dropped}Al{dropped}pha report{dropped}")),
                "Alpha report",
                "{dropped:?}"
            );
            assert_eq!(
                caption_text(&format!("Alpha {dropped} report")),
                "Alpha report"
            );
            assert_eq!(caption_text(&dropped.to_string()), dropped.to_string());
        }
        // KWin keeps these, though they show nothing or little.
        for kept in ['\u{34f}', '\u{3164}', '\u{fe0f}', '\u{fffd}'] {
            let title = format!("Alpha report{kept}");
            assert_eq!(caption_text(&title), title);
        }
        assert_eq!(
            caption_text("Alpha\r\t\u{85}\u{2028}report "),
            "Alpha report"
        );
        assert_eq!(caption_text(""), "");
    }

    #[test]
    fn chromium_tab_status_segments_do_not_hide_the_frame() {
        let caption = "example.comhttps - Google Chrome";
        assert!(caption_starts_with(
            "example.comhttps - Network error - Google Chrome",
            caption
        ));
        assert!(caption_starts_with(
            "example.comhttps - Audio playing - Google Chrome - Nate",
            caption
        ));
        assert!(caption_starts_with(
            "A - B - Network error - Google Chrome",
            "A - B - Google Chrome"
        ));
        assert!(!caption_starts_with(
            "other - Network error - Google Chrome",
            caption
        ));
        assert!(!caption_starts_with(
            "example.comhttps - Network error - Firefox",
            caption
        ));
    }

    #[tokio::test]
    async fn slow_focus_answers_are_waited_for_but_changes_stop_at_once() {
        let mut calls = 0;
        let answered = keep_checking(|| {
            calls += 1;
            let result = if calls < 4 {
                Err(TextFocusError::QueryTimedOut)
            } else {
                Ok(())
            };
            std::future::ready(result)
        })
        .await;
        assert!(answered.is_ok());
        assert_eq!(calls, 4);

        let mut calls = 0;
        let changed = keep_checking(|| {
            calls += 1;
            std::future::ready(Err(TextFocusError::Changed))
        })
        .await;
        assert!(matches!(changed, Err(TextFocusError::Changed)));
        assert_eq!(calls, 1);
    }

    #[test]
    fn insertion_after_existing_editor_text_is_recognized() {
        assert!(is_insertion(
            "kwin-mcp\u{a0}",
            "kwin-mcp\u{a0} list windows",
            " list windows"
        ));
        assert!(is_insertion("ab", "aXYb", "XY"));
        assert_eq!(
            super::rich_text_content("one \r\n\u{200b}\ntwo\u{a0}three\u{fffc} "),
            "onetwothree"
        );
        assert!(is_insertion("", "typed", "typed"));
        assert!(is_insertion("éé", "éXé", "X"));
        assert!(is_insertion("aaaa", "aaXaa", "X"));
        assert!(!is_insertion(
            "kwin-mcp",
            "kwin-mcp list window",
            " list windows"
        ));
        assert!(!is_insertion(
            "kwin-mcp",
            "kwin-mcp  list windows",
            " list windows"
        ));
        assert!(!is_insertion("abc", "aXbYc", "XY"));
        assert!(!is_insertion("abc", "XYbc", "XY"));
    }

    fn non_editable_focus() -> anyhow::Error {
        FocusNotEditable("panel \"Tools\"".to_owned()).into()
    }

    #[test]
    fn ambiguous_window_focus_is_unverified_not_a_delivery_failure() {
        let delivery = TextDelivery::ambiguous_window(27, Some(0));
        assert_eq!(delivery.status, "unverified");
        assert_eq!(delivery.method, "atspi_ambiguous_window");
        assert!(delivery.compositor_acknowledged);
        assert_eq!(delivery.expected_field_characters, Some(27));
        assert_eq!(delivery.observed_field_characters, Some(0));
        assert!(delivery.warning.as_deref().is_some_and(|warning| {
            warning.contains("multiple accessibility windows")
                && warning.contains("Inspect the active field")
        }));
    }

    #[test]
    fn terminal_focus_is_unverified_for_every_submission_size() {
        for submitted in [0, 1, 120] {
            let delivery = TextDelivery::unreadable_field_delivery(
                submitted,
                &anyhow::Error::from(TerminalFocus::default()),
                &anyhow::Error::from(TerminalFocus::default()),
            );
            assert_eq!(delivery.status, "unverified");
            assert_eq!(delivery.method, "terminal");
            assert!(delivery.compositor_acknowledged);
            assert!(delivery.expected_field_characters.is_none());
            assert!(delivery.warning.as_deref().is_some_and(|warning| {
                warning.contains("Inspect the terminal output") && !warning.contains("rejected")
            }));
        }
    }

    #[test]
    fn terminal_seen_only_after_typing_is_still_a_terminal_outcome() {
        let delivery = TextDelivery::unreadable_field_delivery(
            120,
            &non_editable_focus(),
            &anyhow::Error::from(TerminalFocus::default()),
        );
        assert_eq!(delivery.method, "terminal");
        assert_eq!(delivery.status, "unverified");
    }

    #[test]
    fn non_editable_focus_is_not_in_field_only_when_nothing_was_submitted() {
        let idle = TextDelivery::unreadable_field_delivery(
            0,
            &non_editable_focus(),
            &non_editable_focus(),
        );
        assert_eq!(idle.status, "not_in_field");
        assert_eq!(idle.method, "atspi_focus");
        for submitted in [1, 120] {
            let delivery = TextDelivery::unreadable_field_delivery(
                submitted,
                &non_editable_focus(),
                &non_editable_focus(),
            );
            assert_eq!(delivery.status, "unverified");
            assert_eq!(delivery.method, "eis_roundtrip");
            assert!(delivery.warning.as_deref().is_some_and(|warning| {
                warning.contains("may have reached the active application")
            }));
        }
    }

    #[test]
    fn focus_seen_only_before_typing_classifies_an_empty_submission() {
        let delivery = TextDelivery::unreadable_field_delivery(
            0,
            &non_editable_focus(),
            &anyhow::anyhow!("the active window exposes no focused editable text"),
        );
        assert_eq!(delivery.status, "not_in_field");
    }

    #[test]
    fn unexposed_text_stays_unverified_with_the_roundtrip_method() {
        let reason = anyhow::anyhow!(
            "the active window exposes no focused editable text through accessibility"
        );
        let delivery = TextDelivery::unreadable_field_delivery(
            5,
            &anyhow::anyhow!("another read failed"),
            &reason,
        );
        assert_eq!(delivery.status, "unverified");
        assert_eq!(delivery.method, "eis_roundtrip");
    }
}

#[cfg(test)]
mod null_ref_tests {
    use super::{TextReceipt, TextWindow};
    use std::io::{BufRead, Write};

    const SOME_WINDOW: TextWindow<'static> = TextWindow {
        title: "Some Window",
        bounds: [0.0; 4],
        pid: None,
    };

    struct Bus {
        child: std::process::Child,
        dir: std::path::PathBuf,
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    // A registry whose only child is the null reference AT-SPI lists for an
    // app that has no usable root.
    struct NullRegistry;

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl NullRegistry {
        #[zbus(name = "GetChildren")]
        fn get_children(
            &self,
        ) -> zbus::fdo::Result<Vec<(String, zbus::zvariant::OwnedObjectPath)>> {
            let null = zbus::zvariant::OwnedObjectPath::try_from("/org/a11y/atspi/null")
                .map_err(|error| zbus::fdo::Error::Failed(error.to_string()))?;
            Ok(vec![(String::new(), null)])
        }
    }

    // A registry that answers far slower than any discovery budget.
    struct SlowRegistry;

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl SlowRegistry {
        #[zbus(name = "GetChildren")]
        async fn get_children(
            &self,
        ) -> zbus::fdo::Result<Vec<(String, zbus::zvariant::OwnedObjectPath)>> {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            Ok(Vec::new())
        }
    }

    fn start_bus() -> anyhow::Result<(Bus, String)> {
        static BUSES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "kwin-mcp-nullref-{}-{}",
            std::process::id(),
            BUSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir)?;
        let config = dir.join("bus.conf");
        let mut file = std::fs::File::create(&config)?;
        write!(
            file,
            "<busconfig><type>session</type><listen>unix:path={}/bus</listen>\
             <auth>ANONYMOUS</auth><allow_anonymous/>\
             <policy context=\"default\"><allow send_destination=\"*\"/>\
             <allow receive_sender=\"*\"/><allow own=\"*\"/></policy></busconfig>",
            dir.display()
        )?;
        let mut child = std::process::Command::new("dbus-daemon")
            .arg("--config-file")
            .arg(&config)
            .args(["--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        let mut address = String::new();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("dbus-daemon stdout"))?;
        std::io::BufReader::new(stdout).read_line(&mut address)?;
        Ok((Bus { child, dir }, address.trim().to_owned()))
    }

    #[tokio::test]
    async fn a_slow_registry_is_a_timeout_not_an_unobservable_field() -> anyhow::Result<()> {
        let (_bus, address) = start_bus()?;
        let _registry = zbus::connection::Builder::address(address.as_str())?
            .auth_mechanism(zbus::AuthMechanism::Anonymous)
            .name("org.a11y.atspi.Registry")?
            .serve_at("/org/a11y/atspi/accessible/root", SlowRegistry)?
            .build()
            .await?;
        let budget = std::time::Duration::from_millis(300);
        let began = std::time::Instant::now();
        let Err(error) =
            TextReceipt::capture_within(budget, &address, SOME_WINDOW, None, "x").await
        else {
            anyhow::bail!("a registry that never answers produced a focused field");
        };
        assert!(
            error.is::<super::TextDiscoveryTimedOut>(),
            "slowness was not reported as a timeout: {error}"
        );
        assert!(
            error.to_string().contains("timed out after 300ms"),
            "{error}"
        );
        assert!(began.elapsed() < std::time::Duration::from_secs(5));
        Ok(())
    }

    #[tokio::test]
    async fn a_null_app_reference_does_not_hide_the_other_apps() -> anyhow::Result<()> {
        let (_bus, address) = start_bus()?;
        let _registry = zbus::connection::Builder::address(address.as_str())?
            .auth_mechanism(zbus::AuthMechanism::Anonymous)
            .name("org.a11y.atspi.Registry")?
            .serve_at("/org/a11y/atspi/accessible/root", NullRegistry)?
            .build()
            .await?;
        let Err(error) = TextReceipt::capture(&address, SOME_WINDOW, None, "x").await else {
            anyhow::bail!("an empty accessibility tree produced a focused field");
        };
        assert!(
            error.to_string().contains("no focused editable text"),
            "the null reference aborted the search: {error}"
        );
        Ok(())
    }

    type Children = Vec<(String, zbus::zvariant::OwnedObjectPath)>;

    // AT-SPI state bits of the first state word.
    const EDITABLE: u32 = 1 << 7;
    const FOCUSED: u32 = 1 << 12;
    const SHOWING: u32 = 1 << 25;
    // AT-SPI role numbers.
    const FRAME: u32 = 23;
    const SPIN_BUTTON: u32 = 52;
    const APPLICATION: u32 = 75;
    const ENTRY: u32 = 79;

    // One accessible of a stand-in application.
    struct Node {
        name: &'static str,
        role: u32,
        role_name: &'static str,
        states: u32,
        children: Children,
        interfaces: &'static [&'static str],
    }

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl Node {
        #[zbus(property, name = "Name")]
        fn name(&self) -> String {
            self.name.to_owned()
        }
        #[zbus(name = "GetChildren")]
        fn get_children(&self) -> Children {
            self.children.clone()
        }
        #[zbus(name = "GetRole")]
        fn get_role(&self) -> u32 {
            self.role
        }
        #[zbus(name = "GetRoleName")]
        fn get_role_name(&self) -> String {
            self.role_name.to_owned()
        }
        #[zbus(name = "GetState")]
        fn get_state(&self) -> Vec<u32> {
            vec![self.states, 0]
        }
        #[zbus(name = "GetInterfaces")]
        fn get_interfaces(&self) -> Vec<String> {
            self.interfaces
                .iter()
                .map(|interface| format!("org.a11y.atspi.{interface}"))
                .collect()
        }
        #[zbus(name = "GetAttributes")]
        fn get_attributes(&self) -> std::collections::HashMap<String, String> {
            std::collections::HashMap::new()
        }
    }

    struct Extents(i32, i32, i32, i32);

    #[zbus::interface(name = "org.a11y.atspi.Component")]
    impl Extents {
        #[zbus(name = "GetExtents")]
        fn get_extents(&self, _coord_type: u32) -> ((i32, i32, i32, i32),) {
            ((self.0, self.1, self.2, self.3),)
        }
    }

    // An empty text field with the caret at its start.
    struct EmptyText;

    #[zbus::interface(name = "org.a11y.atspi.Text")]
    impl EmptyText {
        #[zbus(property, name = "CharacterCount")]
        fn character_count(&self) -> i32 {
            0
        }
        #[zbus(property, name = "CaretOffset")]
        fn caret_offset(&self) -> i32 {
            0
        }
        #[zbus(name = "GetText")]
        fn get_text(&self, _start: i32, _end: i32) -> String {
            String::new()
        }
        #[zbus(name = "GetNSelections")]
        fn get_n_selections(&self) -> i32 {
            0
        }
    }

    // A number input that holds 7.
    struct Seven;

    #[zbus::interface(name = "org.a11y.atspi.Value")]
    impl Seven {
        #[zbus(property, name = "CurrentValue")]
        fn current_value(&self) -> f64 {
            7.0
        }
    }

    // The registry of a bus with one application.
    struct Registry(Children);

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl Registry {
        #[zbus(name = "GetChildren")]
        fn get_children(&self) -> Children {
            self.0.clone()
        }
    }

    fn path(text: &str) -> anyhow::Result<zbus::zvariant::OwnedObjectPath> {
        Ok(zbus::zvariant::OwnedObjectPath::try_from(text)?)
    }

    /// An application with one 1280x800 frame named `frame_name` that holds a
    /// focused editable entry "answer", readable only with `entry_interfaces`.
    /// With the Value interface the entry is a number input: a spin button.
    async fn serve_application(
        address: &str,
        frame_name: &'static str,
        entry_interfaces: &'static [&'static str],
    ) -> anyhow::Result<(zbus::Connection, zbus::Connection)> {
        let number_input = entry_interfaces.contains(&"Value");
        let application = zbus::connection::Builder::address(address)?
            .auth_mechanism(zbus::AuthMechanism::Anonymous)
            .build()
            .await?;
        let name = application
            .unique_name()
            .ok_or_else(|| anyhow::anyhow!("the application has no bus name"))?
            .to_string();
        let server = application.object_server();
        server
            .at(
                "/app",
                Node {
                    name: "App",
                    role: APPLICATION,
                    role_name: "application",
                    states: SHOWING,
                    children: vec![(name.clone(), path("/frame")?)],
                    interfaces: &["Accessible"],
                },
            )
            .await?;
        server
            .at(
                "/frame",
                Node {
                    name: frame_name,
                    role: FRAME,
                    role_name: "frame",
                    states: SHOWING,
                    children: vec![(name.clone(), path("/entry")?)],
                    interfaces: &["Accessible", "Component"],
                },
            )
            .await?;
        server.at("/frame", Extents(0, 0, 1280, 800)).await?;
        server
            .at(
                "/entry",
                Node {
                    name: "answer",
                    role: if number_input { SPIN_BUTTON } else { ENTRY },
                    role_name: if number_input { "spin button" } else { "entry" },
                    states: FOCUSED | EDITABLE | SHOWING,
                    children: Vec::new(),
                    interfaces: entry_interfaces,
                },
            )
            .await?;
        server.at("/entry", Extents(20, 115, 400, 60)).await?;
        server.at("/entry", EmptyText).await?;
        server.at("/entry", Seven).await?;
        let registry = zbus::connection::Builder::address(address)?
            .auth_mechanism(zbus::AuthMechanism::Anonymous)
            .name("org.a11y.atspi.Registry")?
            .serve_at(
                "/org/a11y/atspi/accessible/root",
                Registry(vec![(name, path("/app")?)]),
            )?
            .build()
            .await?;
        Ok((application, registry))
    }

    fn browser_window(pid: Option<u32>) -> TextWindow<'static> {
        TextWindow {
            title: "New Tab - Google Chrome",
            bounds: [0.0, 0.0, 1280.0, 800.0],
            pid,
        }
    }

    // Chrome names a window's frame after its in-page search bar once that bar
    // was used. The caption then matches no frame, and the window is found as
    // the frame of its own process that covers it.
    #[tokio::test]
    async fn a_frame_renamed_by_its_application_is_bound_through_its_process() -> anyhow::Result<()>
    {
        let (_bus, address) = start_bus()?;
        let _served = serve_application(
            &address,
            "Search bar\n    New Tab",
            &["Accessible", "Component", "Text"],
        )
        .await?;
        let own = std::process::id();

        let Err(by_caption) = TextReceipt::capture(&address, browser_window(None), None, "7").await
        else {
            anyhow::bail!("a frame with another name was bound without knowing its process");
        };
        assert!(
            by_caption.to_string().contains("no focused editable text"),
            "{by_caption}"
        );
        let other = TextReceipt::capture(&address, browser_window(Some(own + 1)), None, "7").await;
        assert!(other.is_err(), "a frame of another process was bound");
        let elsewhere = TextWindow {
            bounds: [0.0, 0.0, 640.0, 480.0],
            ..browser_window(Some(own))
        };
        let moved = TextReceipt::capture(&address, elsewhere, None, "7").await;
        assert!(
            moved.is_err(),
            "a frame that does not cover the window was bound"
        );

        let receipt = TextReceipt::capture(&address, browser_window(Some(own)), None, "7").await?;
        assert_eq!(receipt.expected, "7");
        assert!(!receipt.ambiguous_frame);
        Ok(())
    }

    // A focused editable control without a Text interface cannot be read back,
    // which is not the same as focus on something that takes no text.
    #[tokio::test]
    async fn a_focused_editable_field_without_readable_text_is_named() -> anyhow::Result<()> {
        let (_bus, address) = start_bus()?;
        let _served = serve_application(
            &address,
            "New Tab - Google Chrome",
            &["Accessible", "Component"],
        )
        .await?;
        let Err(error) = TextReceipt::capture(&address, browser_window(None), None, "7").await
        else {
            anyhow::bail!("a field without a Text interface produced a receipt");
        };
        assert!(error.is::<super::UnreadableFocus>(), "{error}");
        let message = error.to_string();
        assert!(
            message.contains("entry \"answer\" at screen (20,115 400x60)"),
            "{message}"
        );
        Ok(())
    }

    // Chrome can leave a number input's text as it was while its value is
    // current: the stand-in's text stays empty and its value is 7.
    #[tokio::test]
    async fn a_number_input_with_stale_text_is_verified_by_its_value() -> anyhow::Result<()> {
        let (_bus, address) = start_bus()?;
        let _served = serve_application(
            &address,
            "New Tab - Google Chrome",
            &["Accessible", "Component", "Text", "Value"],
        )
        .await?;
        let receipt = TextReceipt::capture(&address, browser_window(None), None, "7").await?;
        assert_eq!(receipt.expected_number, Some(7.0));
        let delivery = receipt.confirm().await;
        assert_eq!(delivery.status, "verified", "{:?}", delivery.warning);
        assert_eq!(delivery.method, "atspi_value");
        assert_eq!(delivery.observed_text.as_deref(), Some("7"));
        Ok(())
    }

    #[test]
    fn a_number_that_input_does_not_change_proves_nothing() {
        assert_eq!(super::changed_number("-10", "-105"), Some(-105.0));
        assert_eq!(super::changed_number("", "7"), Some(7.0));
        // A leading zero changes the text, not the number.
        assert_eq!(super::changed_number("10", "010"), None);
        assert_eq!(super::changed_number("", "-"), None);
    }
}
