//! System functions for graphics and video, loaded when the first screen is shown.
//!
//! Linking them the usual way would load all of them at every start, and some editions of
//! Windows come without the media libraries: there the program would not start at all.

use std::{
    ffi::c_void,
    mem::transmute,
    ptr::{null, null_mut},
    sync::{Once, OnceLock},
};
use windows::{
    Win32::{
        Foundation::{E_POINTER, ERROR_PROC_NOT_FOUND, HMODULE},
        Graphics::{
            Direct2D::ID2D1Device,
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_SDK_VERSION, ID3D11Device, ID3D11Texture2D,
            },
            DirectWrite::{DWRITE_FACTORY_TYPE_SHARED, IDWriteFactory},
            Dxgi::{IDXGIAdapter1, IDXGIDevice, IDXGIFactory2},
        },
        Media::MediaFoundation::*,
        System::{
            Com::{
                COINIT_MULTITHREADED, CoIncrementMTAUsage, CoInitializeEx, CoTaskMemFree,
                CoUninitialize,
            },
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        },
    },
    core::{BOOL, Error, GUID, HRESULT, Interface, PCSTR, PCWSTR, Result, w},
};

type Out = *mut *mut c_void;

macro_rules! functions {
    ($($library:literal: $name:ident($($arg:ident: $type:ty),*);)*) => {$(
        #[allow(non_snake_case, clippy::too_many_arguments)]
        unsafe fn $name($($arg: $type),*) -> Result<()> {
            static FOUND: OnceLock<usize> = OnceLock::new();
            let found = match FOUND.get() {
                Some(found) => *found,
                None => {
                    let name = concat!(stringify!($name), "\0");
                    let found = unsafe { find(w!($library), PCSTR(name.as_ptr())) }?;
                    *FOUND.get_or_init(|| found)
                }
            };
            let function: unsafe extern "system" fn($($type),*) -> HRESULT =
                unsafe { transmute(found) };
            unsafe { function($($arg),*) }.ok()
        }
    )*};
}

functions! {
    "mfplat.dll": MFStartup(version: u32, flags: u32);
    "mfplat.dll": MFShutdown();
    "mfplat.dll": MFCreateAttributes(out: Out, size: u32);
    "mfplat.dll": MFCreateMediaType(out: Out);
    "mfplat.dll": MFCreateSample(out: Out);
    "mfplat.dll": MFCreateMemoryBuffer(size: u32, out: Out);
    "mfplat.dll": MFCreateDXGIDeviceManager(token: *mut u32, out: Out);
    "mfplat.dll": MFCreateDXGISurfaceBuffer(kind: *const GUID, surface: *mut c_void, index: u32, bottom_up: BOOL, out: Out);
    "mfplat.dll": MFTEnum2(category: GUID, flags: i32, input: *const MFT_REGISTER_TYPE_INFO, output: *const MFT_REGISTER_TYPE_INFO, attributes: *mut c_void, out: *mut Out, count: *mut u32);
    "dxgi.dll": CreateDXGIFactory1(kind: *const GUID, out: Out);
    "d3d11.dll": D3D11CreateDevice(adapter: *mut c_void, driver: i32, software: HMODULE, flags: u32, levels: *const i32, count: u32, version: u32, device: Out, level: *mut i32, context: Out);
    "d2d1.dll": D2D1CreateDevice(device: *mut c_void, properties: *const c_void, out: Out);
    "dwrite.dll": DWriteCreateFactory(kind: i32, id: *const GUID, out: Out);
}

unsafe fn find(library: PCWSTR, name: PCSTR) -> Result<usize> {
    unsafe {
        // Only from the system folder: this process may run as administrator.
        let library = LoadLibraryExW(library, None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
        let found = GetProcAddress(library, name);
        Ok(found.ok_or(Error::from(ERROR_PROC_NOT_FOUND))? as usize)
    }
}

fn made<T: Interface>(make: impl FnOnce(Out) -> Result<()>) -> Result<T> {
    let mut raw = null_mut();
    make(&mut raw)?;
    if raw.is_null() {
        return Err(E_POINTER.into());
    }
    Ok(unsafe { T::from_raw(raw) })
}

/// The system would unload the encoders and decoders with the last `Media`. But some of them still
/// have threads of their own then, and the program would crash. So from now on, there is always
/// somebody who could still use them. If that fails, everything else works all the same.
fn keep_libraries() {
    static KEPT: Once = Once::new();
    KEPT.call_once(|| _ = unsafe { CoIncrementMTAUsage() });
}

/// The media functions work on this thread for as long as this exists.
pub struct Media {
    _objects: Objects,
}

/// Whether system objects had to be started on this thread, and have to be stopped again.
struct Objects(bool);

impl Media {
    pub fn start() -> Result<Self> {
        unsafe {
            keep_libraries();
            let objects = Objects(CoInitializeEx(None, COINIT_MULTITHREADED).is_ok());
            MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
            Ok(Self { _objects: objects })
        }
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

pub fn graphics_factory() -> Result<IDXGIFactory2> {
    made(|out| unsafe { CreateDXGIFactory1(&IDXGIFactory2::IID, out) })
}

pub fn graphics_device(adapter: &IDXGIAdapter1) -> Result<ID3D11Device> {
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let levels = [D3D_FEATURE_LEVEL_11_0.0];
    made(|out| unsafe {
        D3D11CreateDevice(
            adapter.as_raw(),
            D3D_DRIVER_TYPE_UNKNOWN.0,
            HMODULE::default(),
            flags.0,
            levels.as_ptr(),
            levels.len() as u32,
            D3D11_SDK_VERSION,
            out,
            null_mut(),
            null_mut(),
        )
    })
}

pub fn drawing_device(device: &IDXGIDevice) -> Result<ID2D1Device> {
    made(|out| unsafe { D2D1CreateDevice(device.as_raw(), null(), out) })
}

pub fn text_factory() -> Result<IDWriteFactory> {
    let kind = DWRITE_FACTORY_TYPE_SHARED.0;
    made(|out| unsafe { DWriteCreateFactory(kind, &IDWriteFactory::IID, out) })
}

/// Lets encoders and decoders use the same graphics device as we do.
pub fn device_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    let mut token = 0;
    let manager: IMFDXGIDeviceManager =
        made(|out| unsafe { MFCreateDXGIDeviceManager(&mut token, out) })?;
    unsafe { manager.ResetDevice(device, token)? };
    Ok(manager)
}

pub fn media_type() -> Result<IMFMediaType> {
    made(|out| unsafe { MFCreateMediaType(out) })
}

pub fn sample_of(buffer: &IMFMediaBuffer) -> Result<IMFSample> {
    let sample: IMFSample = made(|out| unsafe { MFCreateSample(out) })?;
    unsafe { sample.AddBuffer(buffer)? };
    Ok(sample)
}

pub fn memory_buffer(size: usize) -> Result<IMFMediaBuffer> {
    made(|out| unsafe { MFCreateMemoryBuffer(size as u32, out) })
}

pub fn texture_buffer(texture: &ID3D11Texture2D) -> Result<IMFMediaBuffer> {
    let kind = &ID3D11Texture2D::IID;
    made(|out| unsafe { MFCreateDXGISurfaceBuffer(kind, texture.as_raw(), 0, false.into(), out) })
}

/// The H.264 encoders of one graphics card, the best one first.
pub fn hardware_encoders(adapter: &[u8]) -> Result<Vec<IMFActivate>> {
    let kind = |subtype| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let (input, output) = (kind(MFVideoFormat_NV12), kind(MFVideoFormat_H264));
    let only: IMFAttributes = made(|out| unsafe { MFCreateAttributes(out, 1) })?;
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    let (mut list, mut count): (Out, u32) = (null_mut(), 0);
    unsafe {
        only.SetBlob(&MFT_ENUM_ADAPTER_LUID, adapter)?;
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags.0,
            &input,
            &output,
            only.as_raw(),
            &mut list,
            &mut count,
        )?;
        let found = (0..count as usize)
            .filter_map(|i| {
                let raw = *list.add(i);
                (!raw.is_null()).then(|| IMFActivate::from_raw(raw))
            })
            .collect();
        CoTaskMemFree(Some(list.cast_const().cast()));
        Ok(found)
    }
}
