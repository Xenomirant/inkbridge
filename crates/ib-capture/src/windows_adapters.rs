//! The computer's graphics adapters (Windows), for choosing the GPU that
//! captures and encodes (ADR-0015).
//!
//! An adapter's id is its PCI vendor and device (`pci-10de-2d05`), so a
//! choice kept in the settings still means the same GPU after a reboot,
//! unlike the LUID; a second identical card gets `#2`.

use windows::Win32::Foundation::{HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter,
    IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
};
use windows::core::Interface;

/// A hardware graphics adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuAdapter {
    /// Stable across reboots: `pci-<vendor>-<device>`.
    pub id: String,
    /// The driver's name for it, e.g. "NVIDIA GeForce RTX 5060".
    pub name: String,
    /// PCI vendor id (0x10de NVIDIA, 0x8086 Intel, 0x1002 AMD, …).
    pub vendor: u32,
    /// Its LUIDs: the first is the GPU's own; DXGI lists an indirect
    /// display (the virtual display driver) as one more adapter that looks
    /// like the GPU rendering it, with a LUID of its own.
    luids: Vec<(i32, u32)>,
}

/// What tells GPUs apart: PCI ids, subsystem, revision and memory.
type Hardware = (u32, u32, u32, u32, usize);

/// For each adapter, the index of the first with the same hardware: an
/// indirect display's adapter maps to its GPU. (Two identical cards would
/// be taken for one; the first is used.)
fn same_as(hardware: &[Hardware]) -> Vec<usize> {
    (0..hardware.len())
        .map(|i| {
            hardware[..i]
                .iter()
                .position(|h| *h == hardware[i])
                .unwrap_or(i)
        })
        .collect()
}

/// The hardware adapters in DXGI's order (the one Windows prefers for this
/// program first), each GPU once; software rasterisers are left out.
pub fn gpu_adapters() -> Vec<GpuAdapter> {
    let descs: Vec<DXGI_ADAPTER_DESC1> = adapters1().into_iter().map(|(_, d)| d).collect();
    let hardware: Vec<Hardware> = descs
        .iter()
        .map(|d| {
            (
                d.VendorId,
                d.DeviceId,
                d.SubSysId,
                d.Revision,
                d.DedicatedVideoMemory,
            )
        })
        .collect();
    let mut out: Vec<(usize, GpuAdapter)> = Vec::new();
    for (i, first) in same_as(&hardware).into_iter().enumerate() {
        let d = &descs[i];
        if let Some((_, gpu)) = out.iter_mut().find(|(f, _)| *f == first) {
            gpu.luids.push(luid(d.AdapterLuid));
            continue;
        }
        let len = d
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(d.Description.len());
        out.push((
            i,
            GpuAdapter {
                id: format!("pci-{:04x}-{:04x}", d.VendorId, d.DeviceId),
                name: String::from_utf16_lossy(&d.Description[..len]),
                vendor: d.VendorId,
                luids: vec![luid(d.AdapterLuid)],
            },
        ));
    }
    out.into_iter().map(|(_, gpu)| gpu).collect()
}

fn luid(l: LUID) -> (i32, u32) {
    (l.HighPart, l.LowPart)
}

/// The hardware adapters with their descriptions, each LUID once.
fn adapters1() -> Vec<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)> {
    let mut out: Vec<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)> = Vec::new();
    // SAFETY: DXGI factory and adapter calls with valid arguments; each
    // result is checked, and enumeration ends at the first error
    // (DXGI_ERROR_NOT_FOUND past the last adapter).
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return out;
        };
        for i in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(i) else {
                break;
            };
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            let software = desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0.cast_unsigned() != 0;
            let listed = out
                .iter()
                .any(|(_, d)| luid(d.AdapterLuid) == luid(desc.AdapterLuid));
            if !software && !listed {
                out.push((adapter, desc));
            }
        }
    }
    out
}

/// The id of the adapter `device` was made on.
pub fn adapter_id_of(device: &ID3D11Device) -> Option<String> {
    // SAFETY: COM calls on a live device; the results are checked.
    let desc = unsafe {
        device
            .cast::<IDXGIDevice>()
            .ok()?
            .GetAdapter()
            .ok()?
            .GetDesc()
            .ok()?
    };
    let want = luid(desc.AdapterLuid);
    gpu_adapters()
        .into_iter()
        .find(|a| a.luids.contains(&want))
        .map(|a| a.id)
}

/// A D3D11 device for capture on the adapter `id`, or on the one Windows
/// prefers for this program (`None`, or an id not present), as
/// `windows-capture` makes it.
pub(crate) fn device_on(
    id: Option<&str>,
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let adapter = id.and_then(|id| {
        let all = gpu_adapters();
        let found = all.iter().position(|a| a.id == id);
        if found.is_none() {
            tracing::warn!(
                id,
                "the chosen GPU is not there; capturing on the default one"
            );
        }
        let want = all[found?].luids[0];
        adapters1()
            .into_iter()
            .find(|(_, d)| luid(d.AdapterLuid) == want)
            .and_then(|(a, _)| a.cast::<IDXGIAdapter>().ok())
    });
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let (mut device, mut context) = (None, None);
    // SAFETY: valid feature-level slice and out-pointers to locals; with an
    // adapter the driver type must be UNKNOWN, without one HARDWARE.
    unsafe {
        D3D11CreateDevice(
            adapter.as_ref(),
            if adapter.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            },
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    device
        .zip(context)
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A virtual display's adapter, which looks like the GPU rendering it,
    /// is that GPU; different GPUs stay apart.
    #[test]
    fn an_adapter_like_an_earlier_one_is_that_one() {
        let rtx = (0x10de, 0x2d05, 0x2506_17aa, 0xa1, 8 << 30);
        let intel = (0x8086, 0x7d67, 0x106f_17aa, 6, 128 << 20);
        assert_eq!(same_as(&[rtx, intel, rtx]), [0, 1, 0]);
        assert_eq!(same_as(&[intel, rtx]), [0, 1]);
    }

    /// Needs a Windows machine with a GPU: `cargo test -p ib-capture -- --ignored adapters`.
    #[test]
    #[ignore = "needs a GPU"]
    fn adapters_are_listed_and_a_device_is_made_on_each() {
        let all = gpu_adapters();
        assert_ne!(all.len(), 0, "no GPU listed");
        for a in &all {
            let (device, _) = device_on(Some(&a.id)).unwrap();
            assert_eq!(
                adapter_id_of(&device).as_deref(),
                Some(a.id.as_str()),
                "{a:?}"
            );
        }
    }
}
