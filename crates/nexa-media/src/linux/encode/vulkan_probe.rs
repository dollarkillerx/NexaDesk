//! Zero-dependency `dlopen("libvulkan.so.1")` Vulkan Video encode capability probe.
//!
//! Reports per-GPU Vulkan Video encode readiness (`VK_KHR_video_encode_queue`,
//! `VK_KHR_video_encode_h264`, `VK_KHR_video_encode_h265`, `VK_KHR_video_encode_av1`,
//! `VK_KHR_video_encode_intra_refresh`) in `nexa-agent doctor` without linking
//! `libvulkan.so.1` or pulling in a full Vulkan SDK/binding crate.
//!
//! Why probe-only today? As measured on modern Linux (including Mesa 26.1.5 on
//! Intel Arrow Lake), ANV still does not expose `VK_KHR_video_encode_*`, whereas
//! `NvencEncoder` and `VaapiEncoder` already cover NVIDIA, Intel, and AMD with
//! HEVC 4:4:4, RFI, VPP, and zero-copy DMA-BUF. This probe establishes a clean,
//! zero-maintenance readiness signal for the future `VulkanVideoBackend` slot.

use std::ffi::{CStr, c_char, c_void};
use std::ptr;

const VK_SUCCESS: i32 = 0;
const VK_STRUCTURE_TYPE_APPLICATION_INFO: u32 = 0;
const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: u32 = 1;
const VK_API_VERSION_1_3: u32 = (1 << 22) | (3 << 12);

#[repr(C)]
struct VkApplicationInfo {
    s_type: u32,
    p_next: *const c_void,
    p_application_name: *const c_char,
    application_version: u32,
    p_engine_name: *const c_char,
    engine_version: u32,
    api_version: u32,
}

#[repr(C)]
struct VkInstanceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    p_application_info: *const VkApplicationInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
}

/// Oversized zeroed buffer for `VkPhysicalDeviceProperties` (spec size 824 bytes).
/// Fixed header offsets guaranteed by Vulkan 1.0+ ABI:
/// - `0..4`:   `apiVersion: u32`
/// - `4..8`:   `driverVersion: u32`
/// - `8..12`:  `vendorID: u32`
/// - `12..16`: `deviceID: u32`
/// - `16..20`: `deviceType: u32`
/// - `20..276`: `deviceName: [c_char; 256]`
#[repr(C, align(8))]
struct RawPhysicalDeviceProps([u8; 4096]);

#[repr(C)]
struct VkExtensionProperties {
    extension_name: [c_char; 256],
    spec_version: u32,
}

type PfnVkVoidFunction = unsafe extern "C" fn();
type PfnVkGetInstanceProcAddr =
    unsafe extern "C" fn(instance: *mut c_void, p_name: *const c_char) -> Option<PfnVkVoidFunction>;
type PfnVkCreateInstance = unsafe extern "C" fn(
    p_create_info: *const VkInstanceCreateInfo,
    p_allocator: *const c_void,
    p_instance: *mut *mut c_void,
) -> i32;
type PfnVkDestroyInstance =
    unsafe extern "C" fn(instance: *mut c_void, p_allocator: *const c_void);
type PfnVkEnumeratePhysicalDevices = unsafe extern "C" fn(
    instance: *mut c_void,
    p_count: *mut u32,
    p_devices: *mut *mut c_void,
) -> i32;
type PfnVkGetPhysicalDeviceProperties =
    unsafe extern "C" fn(physical_device: *mut c_void, p_props: *mut RawPhysicalDeviceProps);
type PfnVkEnumerateDeviceExtensionProperties = unsafe extern "C" fn(
    physical_device: *mut c_void,
    p_layer_name: *const c_char,
    p_count: *mut u32,
    p_props: *mut VkExtensionProperties,
) -> i32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VulkanVideoDevice {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub encode_queue: bool,
    pub encode_h264: bool,
    pub encode_h265: bool,
    pub encode_av1: bool,
    pub intra_refresh: bool,
}

impl VulkanVideoDevice {
    pub fn has_video_encode(&self) -> bool {
        self.encode_queue && (self.encode_h264 || self.encode_h265 || self.encode_av1)
    }

    pub fn summary(&self) -> String {
        let mut codecs = Vec::new();
        if self.encode_h264 {
            codecs.push("H.264");
        }
        if self.encode_h265 {
            codecs.push("HEVC");
        }
        if self.encode_av1 {
            codecs.push("AV1");
        }
        if self.encode_queue && !codecs.is_empty() {
            let ir = if self.intra_refresh {
                ", intra-refresh"
            } else {
                ""
            };
            format!("{} ({}{ir})", self.name, codecs.join("/"))
        } else {
            format!("{} (no VK_KHR_video_encode)", self.name)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VulkanVideoProbe {
    pub loader_present: bool,
    pub devices: Vec<VulkanVideoDevice>,
    pub note: Option<String>,
}

unsafe fn load_instance_fn<T>(
    get_proc: PfnVkGetInstanceProcAddr,
    instance: *mut c_void,
    name: &'static [u8],
) -> Option<T> {
    let sym = unsafe { get_proc(instance, name.as_ptr().cast()) }?;
    Some(unsafe { std::mem::transmute_copy::<PfnVkVoidFunction, T>(&sym) })
}

struct DlHandle(*mut c_void);

impl Drop for DlHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                libc::dlclose(self.0);
            }
        }
    }
}

/// Probes host Vulkan physical devices for `VK_KHR_video_encode_*` extensions via
/// `dlopen("libvulkan.so.1")`. Never fails fatally; returns structured readiness info.
pub fn probe_vulkan_video() -> VulkanVideoProbe {
    // Fixed bare SONAME (Security Invariant §6.6); ld.so resolves via standard cache/RUNPATH.
    let lib = unsafe { libc::dlopen(c"libvulkan.so.1".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
    if lib.is_null() {
        return VulkanVideoProbe {
            loader_present: false,
            devices: Vec::new(),
            note: Some("libvulkan.so.1 not installed".into()),
        };
    }
    let _dl = DlHandle(lib);

    let sym = unsafe { libc::dlsym(lib, c"vkGetInstanceProcAddr".as_ptr()) };
    if sym.is_null() {
        return VulkanVideoProbe {
            loader_present: false,
            devices: Vec::new(),
            note: Some("libvulkan.so.1 missing vkGetInstanceProcAddr".into()),
        };
    }
    let get_proc: PfnVkGetInstanceProcAddr = unsafe { std::mem::transmute(sym) };

    let Some(create_instance) = (unsafe {
        load_instance_fn::<PfnVkCreateInstance>(get_proc, ptr::null_mut(), b"vkCreateInstance\0")
    }) else {
        return VulkanVideoProbe {
            loader_present: true,
            devices: Vec::new(),
            note: Some("vkCreateInstance unavailable".into()),
        };
    };

    let app_info = VkApplicationInfo {
        s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
        p_next: ptr::null(),
        p_application_name: c"nexa-agent".as_ptr(),
        application_version: 1,
        p_engine_name: c"nexadesk".as_ptr(),
        engine_version: 1,
        api_version: VK_API_VERSION_1_3,
    };
    let create_info = VkInstanceCreateInfo {
        s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        p_next: ptr::null(),
        flags: 0,
        p_application_info: &app_info,
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: 0,
        pp_enabled_extension_names: ptr::null(),
    };

    let mut instance: *mut c_void = ptr::null_mut();
    let res = unsafe { create_instance(&create_info, ptr::null(), &mut instance) };
    if res != VK_SUCCESS || instance.is_null() {
        return VulkanVideoProbe {
            loader_present: true,
            devices: Vec::new(),
            note: Some(format!("vkCreateInstance returned {res}")),
        };
    }

    let destroy_instance = unsafe {
        load_instance_fn::<PfnVkDestroyInstance>(get_proc, instance, b"vkDestroyInstance\0")
    };
    let enumerate_phys = unsafe {
        load_instance_fn::<PfnVkEnumeratePhysicalDevices>(
            get_proc,
            instance,
            b"vkEnumeratePhysicalDevices\0",
        )
    };
    let get_props = unsafe {
        load_instance_fn::<PfnVkGetPhysicalDeviceProperties>(
            get_proc,
            instance,
            b"vkGetPhysicalDeviceProperties\0",
        )
    };
    let enum_exts = unsafe {
        load_instance_fn::<PfnVkEnumerateDeviceExtensionProperties>(
            get_proc,
            instance,
            b"vkEnumerateDeviceExtensionProperties\0",
        )
    };

    let mut devices = Vec::new();
    let mut note = None;

    if let (Some(enumerate_phys), Some(get_props), Some(enum_exts)) =
        (enumerate_phys, get_props, enum_exts)
    {
        let mut count: u32 = 0;
        let rc = unsafe { enumerate_phys(instance, &mut count, ptr::null_mut()) };
        if rc == VK_SUCCESS && count > 0 {
            let mut handles = vec![ptr::null_mut(); count.min(32) as usize];
            let mut cap = handles.len() as u32;
            let rc2 = unsafe { enumerate_phys(instance, &mut cap, handles.as_mut_ptr()) };
            if rc2 >= 0 {
                handles.truncate(cap as usize);
                for dev in handles {
                    let mut raw = RawPhysicalDeviceProps([0u8; 4096]);
                    unsafe { get_props(dev, &mut raw) };
                    let vendor_id = u32::from_ne_bytes(raw.0[8..12].try_into().unwrap());
                    let device_id = u32::from_ne_bytes(raw.0[12..16].try_into().unwrap());
                    let name_slice = &raw.0[20..276];
                    let nul = name_slice.iter().position(|&b| b == 0).unwrap_or(255);
                    let name = String::from_utf8_lossy(&name_slice[..nul]).into_owned();

                    let mut ext_count: u32 = 0;
                    let mut encode_queue = false;
                    let mut encode_h264 = false;
                    let mut encode_h265 = false;
                    let mut encode_av1 = false;
                    let mut intra_refresh = false;

                    if unsafe { enum_exts(dev, ptr::null(), &mut ext_count, ptr::null_mut()) }
                        == VK_SUCCESS
                        && ext_count > 0
                    {
                        let mut exts: Vec<VkExtensionProperties> = (0..ext_count.min(2048))
                            .map(|_| VkExtensionProperties {
                                extension_name: [0; 256],
                                spec_version: 0,
                            })
                            .collect();
                        let mut ext_cap = exts.len() as u32;
                        if unsafe { enum_exts(dev, ptr::null(), &mut ext_cap, exts.as_mut_ptr()) }
                            >= 0
                        {
                            exts.truncate(ext_cap as usize);
                            for ext in &exts {
                                let Ok(s) =
                                    unsafe { CStr::from_ptr(ext.extension_name.as_ptr()) }.to_str()
                                else {
                                    continue;
                                };
                                match s {
                                    "VK_KHR_video_encode_queue" => encode_queue = true,
                                    "VK_KHR_video_encode_h264" => encode_h264 = true,
                                    "VK_KHR_video_encode_h265" => encode_h265 = true,
                                    "VK_KHR_video_encode_av1" => encode_av1 = true,
                                    "VK_KHR_video_encode_intra_refresh" => intra_refresh = true,
                                    _ => {}
                                }
                            }
                        }
                    }

                    devices.push(VulkanVideoDevice {
                        name,
                        vendor_id,
                        device_id,
                        encode_queue,
                        encode_h264,
                        encode_h265,
                        encode_av1,
                        intra_refresh,
                    });
                }
            }
        } else {
            note = Some(format!("vkEnumeratePhysicalDevices returned {rc} (count={count})"));
        }
    } else {
        note = Some("Vulkan instance functions incomplete".into());
    }

    if let Some(destroy) = destroy_instance {
        unsafe { destroy(instance, ptr::null()) };
    }

    VulkanVideoProbe {
        loader_present: true,
        devices,
        note,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_summary_formats_codecs_and_missing_encode() {
        let nv = VulkanVideoDevice {
            name: "RTX 5060 Ti".into(),
            vendor_id: 0x10de,
            device_id: 0x2d04,
            encode_queue: true,
            encode_h264: true,
            encode_h265: true,
            encode_av1: true,
            intra_refresh: true,
        };
        assert!(nv.has_video_encode());
        assert_eq!(nv.summary(), "RTX 5060 Ti (H.264/HEVC/AV1, intra-refresh)");

        let anv = VulkanVideoDevice {
            name: "Intel(R) Graphics (ARL)".into(),
            vendor_id: 0x8086,
            device_id: 0x7d67,
            encode_queue: false,
            encode_h264: false,
            encode_h265: false,
            encode_av1: false,
            intra_refresh: false,
        };
        assert!(!anv.has_video_encode());
        assert!(anv.summary().contains("no VK_KHR_video_encode"));
    }

    #[test]
    fn probe_vulkan_video_never_panics() {
        let p = probe_vulkan_video();
        // Succeeds cleanly whether libvulkan.so.1 is present or absent.
        if p.loader_present {
            for d in &p.devices {
                assert!(!d.name.is_empty());
            }
        }
    }
}
