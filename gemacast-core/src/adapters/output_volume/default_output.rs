//! Windows default render endpoint inspection and temporary isolation.
//!
//! When the phone acts as a PC microphone, the PC writes the phone's voice into
//! the virtual cable output (`CABLE Input`). If the system default render
//! endpoint is that same virtual cable, any music played by the PC also lands
//! on `CABLE Output` and is captured by whichever app is recording the
//! microphone. Temporarily switching the default render endpoint to a physical
//! output for the microphone session prevents that loop.
//!
//! `IPolicyConfig` is an undocumented but de-facto standard Core Audio
//! interface; its vtable layout must match `PolicyConfig.h` exactly.

use std::ffi::c_void;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, ERole, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eCommunications,
    eConsole, eMultimedia, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ,
    StructuredStorage::PropVariantClear,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::core::{ComInterface, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, interface};

const POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

#[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfig: IUnknown {
    fn GetMixFormat(&self, device: PCWSTR, format: *mut *mut c_void) -> HRESULT;
    fn GetDeviceFormat(&self, device: PCWSTR, default: i32, format: *mut *mut c_void) -> HRESULT;
    fn ResetDeviceFormat(&self, device: PCWSTR) -> HRESULT;
    fn SetDeviceFormat(
        &self,
        device: PCWSTR,
        endpoint: *mut c_void,
        mix: *mut c_void,
    ) -> HRESULT;
    fn GetProcessingPeriod(
        &self,
        device: PCWSTR,
        default: i32,
        period: *mut i64,
        minimum: *mut i64,
    ) -> HRESULT;
    fn SetProcessingPeriod(&self, device: PCWSTR, period: *mut i64) -> HRESULT;
    fn GetShareMode(&self, device: PCWSTR, mode: *mut *mut c_void) -> HRESULT;
    fn SetShareMode(&self, device: PCWSTR, mode: *mut c_void) -> HRESULT;
    fn GetPropertyValue(
        &self,
        device: PCWSTR,
        store: i32,
        key: *const windows::core::GUID,
        value: *mut c_void,
    ) -> HRESULT;
    fn SetPropertyValue(
        &self,
        device: PCWSTR,
        store: i32,
        key: *const windows::core::GUID,
        value: *mut c_void,
    ) -> HRESULT;
    fn SetDefaultEndpoint(&self, device: PCWSTR, role: ERole) -> HRESULT;
    fn SetEndpointVisibility(&self, device: PCWSTR, visible: i32) -> HRESULT;
}

/// A Windows render endpoint that can be made the system default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderEndpoint {
    pub id: String,
    pub name: String,
}

/// State saved before temporarily switching the default output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultOutputGuard {
    original: RenderEndpoint,
    switched: bool,
}

/// Any string used to recognize a virtual cable output by name.
pub fn is_virtual_output_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("cable input")
        || lower.contains("blackhole 2ch")
        || lower.contains("gemacast mic")
}

pub fn virtual_output_warning(name: &str) -> String {
    format!(
        "检测到系统默认输出是虚拟音频端点「{name}」。电脑正在播放的音乐会混入麦克风录音。\
         建议将 Windows 默认输出切回扬声器/耳机，并让会议/录音软件的麦克风输入选择 VB-CABLE 的 CABLE Output。"
    )
}

unsafe fn enumerator() -> Option<IMMDeviceEnumerator> {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()
}

unsafe fn endpoint_id(device: &IMMDevice) -> Option<String> {
    unsafe {
        let id = device.GetId().ok()?;
        let text = id.to_string().ok();
        CoTaskMemFree(Some(id.0.cast()));
        text
    }
}

unsafe fn endpoint_name(device: &IMMDevice) -> Option<String> {
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let mut value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let name = if value.Anonymous.Anonymous.vt == VT_LPWSTR {
            value.Anonymous.Anonymous.Anonymous.pwszVal.to_string().ok()
        } else {
            None
        };
        let _ = PropVariantClear(&mut value);
        name
    }
}

unsafe fn render_endpoint(device: &IMMDevice) -> Option<RenderEndpoint> {
    Some(RenderEndpoint {
        id: unsafe { endpoint_id(device) }?,
        name: unsafe { endpoint_name(device) }.unwrap_or_default(),
    })
}

/// Returns the current default render endpoint (eConsole role).
pub fn default_render_endpoint() -> Option<RenderEndpoint> {
    unsafe {
        let enumerator = enumerator()?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        render_endpoint(&device)
    }
}

/// Returns all active render endpoints, excluding the given endpoint id.
pub fn active_render_endpoints() -> Vec<RenderEndpoint> {
    let Some(enumerator) = (unsafe { enumerator() }) else {
        return Vec::new();
    };
    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) })
    else {
        return Vec::new();
    };
    let count = unsafe { collection.GetCount() }.unwrap_or(0);
    (0..count)
        .filter_map(|index| {
            let device = unsafe { collection.Item(index) }.ok()?;
            unsafe { render_endpoint(&device) }
        })
        .collect()
}

/// Returns the current default output and a physical fallback (preferring
/// headphones/headsets, then any non-virtual active output).
pub fn physical_fallback_for(
    current: &RenderEndpoint,
    endpoints: &[RenderEndpoint],
) -> Option<RenderEndpoint> {
    endpoints
        .iter()
        .filter(|endpoint| {
            endpoint.id != current.id
                && !endpoint.name.is_empty()
                && !is_virtual_output_name(&endpoint.name)
        })
        .max_by_key(|endpoint| {
            let lower = endpoint.name.to_ascii_lowercase();
            let headphones = lower.contains("headphone") || lower.contains("headset");
            (headphones, !lower.contains("speaker"))
        })
        .cloned()
}

unsafe fn set_default_endpoint(id: &str) -> Result<(), String> {
    let policy: IUnknown = unsafe { CoCreateInstance::<_, IUnknown>(&POLICY_CONFIG_CLIENT, None, CLSCTX_ALL) }
        .map_err(|e| format!("IPolicyConfig 不可用: {e}"))?;
    let policy = unsafe { policy.cast::<IPolicyConfig>() }
        .map_err(|e| format!("IPolicyConfig 接口转换失败: {e}"))?;
    let id = windows::core::HSTRING::from(id);
    for role in [eConsole, eMultimedia, eCommunications] {
        let hr = unsafe { policy.SetDefaultEndpoint(PCWSTR(id.as_ptr()), role) };
        if hr.is_err() {
            return Err(format!("切换默认输出失败: {hr:?}"));
        }
    }
    Ok(())
}

/// If the default render endpoint is a virtual cable, temporarily switch the
/// system default to a physical endpoint. The returned guard restores the
/// original default on drop (or explicitly via `restore`).
pub fn isolate_default_output() -> Result<DefaultOutputGuard, String> {
    let original = default_render_endpoint()
        .ok_or_else(|| "无法读取当前系统默认输出设备".to_string())?;
    if !is_virtual_output_name(&original.name) {
        return Ok(DefaultOutputGuard {
            original,
            switched: false,
        });
    }
    let fallback = physical_fallback_for(&original, &active_render_endpoints())
        .ok_or_else(|| virtual_output_warning(&original.name))?;
    unsafe { set_default_endpoint(&fallback.id) }?;
    tracing::info!(
        "[AudioRouting] Temporarily switched default output from '{}' to '{}'",
        original.name,
        fallback.name
    );
    Ok(DefaultOutputGuard {
        original,
        switched: true,
    })
}

impl DefaultOutputGuard {
    pub fn switched(&self) -> bool {
        self.switched
    }

    pub fn original_name(&self) -> &str {
        &self.original.name
    }

    /// Restore the saved default output. Idempotent; logs restoration failure.
    pub fn restore(&mut self) -> Result<(), String> {
        if !self.switched {
            return Ok(());
        }
        let result = unsafe { set_default_endpoint(&self.original.id) };
        self.switched = false;
        if let Err(error) = &result {
            tracing::warn!("[AudioRouting] Failed to restore default output: {error}");
        } else {
            tracing::info!(
                "[AudioRouting] Restored default output to '{}'",
                self.original.name
            );
        }
        result
    }
}

impl Drop for DefaultOutputGuard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_virtual_output_names_case_insensitively() {
        assert!(is_virtual_output_name("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(is_virtual_output_name("BlackHole 2ch"));
        assert!(is_virtual_output_name("Gemacast Mic"));
        assert!(!is_virtual_output_name("CABLE Output (VB-Audio Virtual Cable)"));
        assert!(!is_virtual_output_name("Speakers (Realtek(R) Audio)"));
    }

    #[test]
    fn picks_physical_fallback_preferring_headphones() {
        let current = RenderEndpoint {
            id: "cable".into(),
            name: "CABLE Input (VB-Audio Virtual Cable)".into(),
        };
        let endpoints = vec![
            current.clone(),
            RenderEndpoint {
                id: "speakers".into(),
                name: "Speakers (Realtek)".into(),
            },
            RenderEndpoint {
                id: "headphones".into(),
                name: "Headphones (USB Audio)".into(),
            },
            RenderEndpoint {
                id: "other-cable".into(),
                name: "BlackHole 2ch".into(),
            },
        ];
        assert_eq!(
            physical_fallback_for(&current, &endpoints),
            Some(RenderEndpoint {
                id: "headphones".into(),
                name: "Headphones (USB Audio)".into(),
            })
        );
    }

    #[test]
    fn default_output_inspection_does_not_panic() {
        let _ = default_render_endpoint();
        let _ = active_render_endpoints();
    }
}
