pub mod dashboard;
pub mod overlay_pill;
pub mod tray;

pub const WM_APP_TRAY: u32 = 0x8001;
pub const WM_APP_OPEN_DASHBOARD: u32 = 0x8002;
pub const WM_APP_PILL_EVENT: u32 = 0x8003;
pub const WM_APP_MODEL_STATUS: u32 = 0x8004;
pub const WM_APP_REFRESH_DASHBOARD: u32 = 0x8005;
pub const WM_APP_HOTKEY_SWITCH: u32 = 0x8006;
pub const WM_APP_DASH_DATA: u32 = 0x8007;
pub const WM_APP_MICS_READY: u32 = 0x8008;
