//! Screen media pipeline (Windows only): DXGI Desktop Duplication capture with the
//! mouse pointer composited in, BGRA -> NV12 on the GPU video processor, Media
//! Foundation H.264 encode (hardware MFT first, software MFT fallback) and MF H.264
//! decode to CPU NV12.
//!
//! # Threading
//! Every D3D11 object here comes from one [`Gpu`] whose device is created with
//! multithread protection on, and Media Foundation runs in the COM multithreaded
//! apartment. All public types are `Send`, so a pipeline can be moved to a dedicated
//! thread, but none is `Sync`: use each object from one thread at a time. A thread
//! that uses an [`Encoder`] or [`Decoder`] must not be a COM STA thread (a thread
//! that never initialized COM is fine: it joins the process MTA implicitly; the
//! constructors initialize the MTA on the calling thread).
pub mod capture;
pub mod convert;
pub mod decode;
pub mod encode;
pub mod power;

pub use capture::{CaptureResult, Capturer};
pub use convert::Nv12Converter;
pub use decode::{Decoder, Nv12Frame};
pub use encode::{EncodedFrame, Encoder};
/// Re-export so callers (and tests) use the exact `windows` version these types use.
pub use windows;

use std::sync::OnceLock;
use windows::core::{Interface, HRESULT};
use windows::Win32::Foundation::{HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput1,
    DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_OUTPUT_DESC,
};
use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("{context}: {source}")]
    Win {
        context: &'static str,
        source: windows::core::Error,
    },
    #[error("no display output {0}")]
    NoOutput(u32),
    #[error("no usable H.264 encoder: {0}")]
    NoEncoder(String),
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    #[error("unsupported: {0}")]
    Unsupported(String),
}

pub(crate) trait Ctx<T> {
    fn ctx(self, context: &'static str) -> Result<T, MediaError>;
}

impl<T> Ctx<T> for windows::core::Result<T> {
    fn ctx(self, context: &'static str) -> Result<T, MediaError> {
        self.map_err(|source| MediaError::Win { context, source })
    }
}

impl MediaError {
    /// The HRESULT behind a Windows error, if any.
    pub fn hresult(&self) -> Option<HRESULT> {
        match self {
            MediaError::Win { source, .. } => Some(source.code()),
            _ => None,
        }
    }
}

/// D3D11 device + immediate context on the adapter that drives a display.
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    adapter_name: String,
}

// SAFETY: the device is free-threaded and created multithread-protected, which also
// serializes the immediate context; see the crate-level threading rule.
unsafe impl Send for Gpu {}

/// One desktop-attached DXGI output, in enumeration order (adapter, then output).
pub(crate) struct OutputEntry {
    pub adapter: IDXGIAdapter1,
    pub adapter_desc: DXGI_ADAPTER_DESC1,
    pub output: IDXGIOutput1,
    pub output_desc: DXGI_OUTPUT_DESC,
}

impl OutputEntry {
    pub fn adapter_name(&self) -> String {
        wide_to_string(&self.adapter_desc.Description)
    }
    pub fn device_name(&self) -> String {
        wide_to_string(&self.output_desc.DeviceName)
    }
    pub fn is_software(&self) -> bool {
        self.adapter_desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
    }
}

pub(crate) fn wide_to_string(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

/// All outputs attached to the desktop, across every adapter. `display_index`
/// everywhere in this crate indexes this list.
pub(crate) fn desktop_outputs() -> Result<Vec<OutputEntry>, MediaError> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ctx("CreateDXGIFactory1")?;
    let mut list = Vec::new();
    let mut a = 0;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(a) } {
        a += 1;
        let adapter_desc = unsafe { adapter.GetDesc1() }.ctx("IDXGIAdapter1::GetDesc1")?;
        let mut o = 0;
        while let Ok(output) = unsafe { adapter.EnumOutputs(o) } {
            o += 1;
            let output_desc = unsafe { output.GetDesc() }.ctx("IDXGIOutput::GetDesc")?;
            if !output_desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let Ok(output) = output.cast::<IDXGIOutput1>() else {
                continue;
            };
            list.push(OutputEntry {
                adapter: adapter.clone(),
                adapter_desc,
                output,
                output_desc,
            });
        }
    }
    Ok(list)
}

pub(crate) fn same_luid(a: LUID, b: LUID) -> bool {
    a.LowPart == b.LowPart && a.HighPart == b.HighPart
}

/// LUID of the adapter a device was created on.
pub(crate) fn device_luid(device: &ID3D11Device) -> Result<LUID, MediaError> {
    let dxgi: IDXGIDevice = device.cast().ctx("ID3D11Device as IDXGIDevice")?;
    let adapter = unsafe { dxgi.GetAdapter() }.ctx("IDXGIDevice::GetAdapter")?;
    Ok(unsafe { adapter.GetDesc() }
        .ctx("IDXGIAdapter::GetDesc")?
        .AdapterLuid)
}

/// Video-capable, multithread-protected D3D11 device on `adapter` (`None` = the
/// default hardware adapter).
pub(crate) fn create_device(
    adapter: Option<&IDXGIAdapter1>,
) -> Result<(ID3D11Device, ID3D11DeviceContext), MediaError> {
    let levels: [D3D_FEATURE_LEVEL; 2] = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;
    let driver = if adapter.is_some() {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_HARDWARE
    };
    unsafe {
        D3D11CreateDevice(
            adapter
                .map(|a| a.cast::<IDXGIAdapter>())
                .transpose()
                .ctx("IDXGIAdapter")?
                .as_ref(),
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .ctx("D3D11CreateDevice(VIDEO_SUPPORT)")?;
    let device = device.expect("D3D11CreateDevice returned no device");
    let context = context.expect("D3D11CreateDevice returned no context");
    let mt: ID3D11Multithread = device.cast().ctx("ID3D11Multithread")?;
    unsafe { _ = mt.SetMultithreadProtected(true) };
    Ok((device, context))
}

impl Gpu {
    /// Creates a video-capable device on the adapter that owns desktop output
    /// `display_index`. If that adapter cannot create one (e.g. a virtual display
    /// adapter), falls back to the first desktop output on a hardware adapter that
    /// can; [`Capturer::new`] makes the same choice. The pick is logged to stderr.
    pub fn for_output(display_index: u32) -> Result<Gpu, MediaError> {
        let outputs = desktop_outputs()?;
        let wanted = outputs
            .get(display_index as usize)
            .ok_or(MediaError::NoOutput(display_index))?;
        let first_err = match create_device(Some(&wanted.adapter)) {
            Ok((device, context)) if !wanted.is_software() => {
                eprintln!(
                    "media: display {display_index} = {} on \"{}\"",
                    wanted.device_name(),
                    wanted.adapter_name()
                );
                return Ok(Gpu {
                    device,
                    context,
                    adapter_name: wanted.adapter_name(),
                });
            }
            Ok(_) => MediaError::Unsupported(format!(
                "\"{}\" is a software adapter",
                wanted.adapter_name()
            )),
            Err(e) => e,
        };
        for (i, entry) in outputs.iter().enumerate() {
            if entry.is_software() {
                continue;
            }
            if let Ok((device, context)) = create_device(Some(&entry.adapter)) {
                eprintln!(
                    "media: display {display_index} (\"{}\") unusable ({first_err}); using display {i} = {} on \"{}\"",
                    wanted.adapter_name(),
                    entry.device_name(),
                    entry.adapter_name()
                );
                return Ok(Gpu {
                    device,
                    context,
                    adapter_name: entry.adapter_name(),
                });
            }
        }
        Err(first_err)
    }

    /// Description of the adapter the device lives on.
    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    /// Whether desktop output `display_index` is driven by this device's adapter
    /// (so a [`Capturer`] for it can reuse this `Gpu`).
    pub fn serves_output(&self, display_index: u32) -> bool {
        let Ok(luid) = device_luid(&self.device) else {
            return false;
        };
        desktop_outputs().is_ok_and(|outputs| {
            outputs
                .get(display_index as usize)
                .is_some_and(|e| same_luid(e.adapter_desc.AdapterLuid, luid))
        })
    }
}

/// One desktop output, as [`list_displays`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    /// Position in the DXGI enumeration (`display_index`); changes on hot-plug.
    pub index: u32,
    /// Windows device name, e.g. `\\.\DISPLAY2`; stable while the display stays.
    pub device: String,
    /// Desktop rectangle (the primary display starts at (0, 0)).
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Every output attached to the desktop, in `display_index` order.
pub fn list_displays() -> Result<Vec<DisplayInfo>, MediaError> {
    Ok(desktop_outputs()?
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let r = e.output_desc.DesktopCoordinates;
            DisplayInfo {
                index: i as u32,
                device: e.device_name(),
                x: r.left,
                y: r.top,
                width: (r.right - r.left).max(0) as u32,
                height: (r.bottom - r.top).max(0) as u32,
            }
        })
        .collect())
}

/// Current `display_index` of the output named `device` (`None` = not attached).
pub fn display_index_of(device: &str) -> Option<u32> {
    list_displays()
        .ok()?
        .into_iter()
        .find(|d| d.device == device)
        .map(|d| d.index)
}

/// One line per desktop output, in `display_index` order: device name, adapter,
/// desktop rectangle.
pub fn describe_displays() -> Result<Vec<String>, MediaError> {
    Ok(desktop_outputs()?
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let r = e.output_desc.DesktopCoordinates;
            format!(
                "{i}: {} on \"{}\"{} at ({}, {}) {}x{}",
                e.device_name(),
                e.adapter_name(),
                if e.is_software() { " (software)" } else { "" },
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top
            )
        })
        .collect())
}

/// Initializes the COM MTA on the calling thread and starts Media Foundation once per
/// process (MF is never shut down; it lives as long as the process).
pub(crate) fn mf_init() -> Result<(), MediaError> {
    // S_FALSE (already MTA) is fine; RPC_E_CHANGED_MODE (an STA thread) is the
    // caller's problem per the threading rule, MF calls will tell.
    unsafe { _ = CoInitializeEx(None, COINIT_MULTITHREADED) };
    static STARTED: OnceLock<Result<(), HRESULT>> = OnceLock::new();
    (*STARTED
        .get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| e.code())))
    .map_err(|code| MediaError::Win {
        context: "MFStartup",
        source: code.into(),
    })
}
