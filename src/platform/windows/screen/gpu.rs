//! The graphics card a monitor is connected to, and converting pictures on it.

use super::{camera::Camera, libraries};
use crate::{geometry::Screen, screen::Size};
use anyhow::{Context, Result};
use std::{
    mem::ManuallyDrop,
    sync::{Arc, Mutex, Weak},
};
use windows::{
    Win32::{
        Foundation::{LUID, POINT, RECT},
        Graphics::{
            Direct3D11::*,
            Dxgi::{
                Common::*, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIFactory2, IDXGIOutput1,
            },
            Gdi::{
                DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, HMONITOR,
                MONITOR_DEFAULTTONEAREST, MonitorFromPoint,
            },
        },
    },
    core::{Interface, PCWSTR},
};

pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub factory: IDXGIFactory2,
    /// The monitor this was made for. Nothing if it is not connected to any graphics card,
    /// as in a remote session.
    pub output: Option<IDXGIOutput1>,
    /// Captures the monitor, as long as anybody wants to see it.
    pub camera: Mutex<Option<Arc<Camera>>>,
    monitor: HMONITOR,
    adapter: LUID,
}

/// The device looks after itself, see below, and everything else here can be used on any thread.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

fn monitor_of(screen: &Screen) -> HMONITOR {
    let center = POINT {
        x: screen.x + screen.w / 2,
        y: screen.y + screen.h / 2,
    };
    unsafe { MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST) }
}

impl Gpu {
    /// The same one for everybody who captures this screen at the same time.
    pub fn to_capture(screen: &Screen) -> Result<Arc<Self>> {
        static LATEST: Mutex<Weak<Gpu>> = Mutex::new(Weak::new());
        let mut latest = LATEST.lock().unwrap();
        let works = |gpu: &Arc<Self>| unsafe {
            gpu.monitor == monitor_of(screen)
                && gpu.factory.IsCurrent().as_bool()
                && gpu.device.GetDeviceRemovedReason().is_ok()
        };
        if let Some(gpu) = latest.upgrade().filter(works) {
            return Ok(gpu);
        }
        let gpu = Arc::new(Self::for_screen(screen)?);
        *latest = Arc::downgrade(&gpu);
        Ok(gpu)
    }

    /// Uses the graphics card that the monitor is connected to, because only that one can
    /// capture it, and any other would have to copy every picture to it.
    pub fn for_screen(screen: &Screen) -> Result<Self> {
        unsafe {
            let monitor = monitor_of(screen);
            let factory = libraries::graphics_factory()?;
            let mut first = None::<IDXGIAdapter1>;
            let mut found = None;
            'search: for i in 0.. {
                let Ok(adapter) = factory.EnumAdapters1(i) else {
                    break;
                };
                for j in 0.. {
                    let Ok(output) = adapter.EnumOutputs(j) else {
                        break;
                    };
                    if output.GetDesc()?.Monitor == monitor {
                        found = Some((adapter, output.cast::<IDXGIOutput1>()?));
                        break 'search;
                    }
                }
                first.get_or_insert(adapter);
            }
            let (adapter, output) = match found {
                Some((adapter, output)) => (adapter, Some(output)),
                None => (first.context("there is no graphics card")?, None),
            };
            let device =
                libraries::graphics_device(&adapter).context("starting the graphics card")?;
            // Encoders and decoders use the device from threads of their own.
            let _ = device
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            Ok(Self {
                context: device.GetImmediateContext()?,
                device,
                factory,
                output,
                camera: Mutex::default(),
                monitor,
                adapter: adapter.GetDesc1()?.AdapterLuid,
            })
        }
    }

    /// How many graphics cards there are. What Windows does without one does not count.
    pub fn cards(&self) -> usize {
        let is_real = |adapter: &IDXGIAdapter1| {
            let software = DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32;
            unsafe { adapter.GetDesc1() }.is_ok_and(|desc| desc.Flags & software == 0)
        };
        (0..)
            .map_while(|i| unsafe { self.factory.EnumAdapters1(i) }.ok())
            .filter(is_real)
            .count()
    }

    pub fn adapter(&self) -> [u8; 8] {
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&self.adapter.LowPart.to_le_bytes());
        bytes[4..].copy_from_slice(&self.adapter.HighPart.to_le_bytes());
        bytes
    }

    /// How often the monitor is drawn per second. 0 or 1 if the system does not know.
    pub fn refresh_rate(&self) -> u32 {
        let desc = self.output.as_ref().map(|o| unsafe { o.GetDesc() });
        let Some(Ok(desc)) = desc else { return 0 };
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let name = PCWSTR(desc.DeviceName.as_ptr());
        let _ = unsafe { EnumDisplaySettingsW(name, ENUM_CURRENT_SETTINGS, &mut mode) };
        mode.dmDisplayFrequency
    }

    pub fn texture(&self, size: Size, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
        self.make_texture(
            size,
            format,
            D3D11_USAGE_DEFAULT,
            D3D11_BIND_RENDER_TARGET.0,
            0,
            0,
        )
    }

    /// One the processor can read.
    pub fn readable(&self, size: Size, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
        let access = D3D11_CPU_ACCESS_READ.0;
        self.make_texture(size, format, D3D11_USAGE_STAGING, 0, access, 0)
    }

    /// One that another process can open, and that only one of them can use at a time.
    pub fn shareable(&self, size: Size, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
        self.make_texture(
            size,
            format,
            D3D11_USAGE_DEFAULT,
            D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0,
            0,
            D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0,
        )
    }

    fn make_texture(
        &self,
        size: Size,
        format: DXGI_FORMAT,
        usage: D3D11_USAGE,
        bind: i32,
        access: i32,
        misc: i32,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: usage,
            BindFlags: bind as u32,
            CPUAccessFlags: access as u32,
            MiscFlags: misc as u32,
        };
        let mut texture = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))?
        };
        texture.context("no texture")
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Direction {
    /// From the colors of a screen to those of a video.
    ToVideo,
    ToScreen,
}

/// Scales pictures and converts their colors.
pub struct Converter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    kinds: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    pub from: Size,
}

impl Converter {
    pub fn new(gpu: &Gpu, from: Size, to: Size, direction: Direction) -> Result<Self> {
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: from.0,
            InputHeight: from.1,
            OutputFrameRate: rate,
            OutputWidth: to.0,
            OutputHeight: to.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        unsafe {
            let device: ID3D11VideoDevice = gpu.device.cast()?;
            let context: ID3D11VideoContext1 = gpu.context.cast()?;
            let kinds = device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = device.CreateVideoProcessor(&kinds, 0)?;
            let screen = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
            let video = DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709;
            let (input, output) = match direction {
                Direction::ToVideo => (screen, video),
                Direction::ToScreen => (video, screen),
            };
            context.VideoProcessorSetStreamColorSpace1(&processor, 0, input);
            context.VideoProcessorSetOutputColorSpace1(&processor, output);
            // Graphics cards like to "improve" films, which ruins text.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let whole = rect((0, 0, to.0, to.1));
            context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&whole));
            Ok(Self {
                device,
                context,
                kinds,
                processor,
                from,
            })
        }
    }

    /// Draws the top left `part` of a picture at `place`, and black around it. `slice` is its
    /// number if the texture holds several pictures.
    pub fn convert(
        &self,
        source: &ID3D11Texture2D,
        slice: u32,
        part: Size,
        target: &ID3D11Texture2D,
        place: (i32, i32, u32, u32),
    ) -> Result<()> {
        let input = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: slice,
                },
            },
        };
        let output = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let (from, to) = (rect((0, 0, part.0, part.1)), rect(place));
        let (mut source_view, mut target_view) = (None, None);
        unsafe {
            self.device.CreateVideoProcessorInputView(
                source,
                &self.kinds,
                &input,
                Some(&mut source_view),
            )?;
            self.device.CreateVideoProcessorOutputView(
                target,
                &self.kinds,
                &output,
                Some(&mut target_view),
            )?;
            let context = &self.context;
            context.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&from));
            context.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&to));
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(source_view),
                ..Default::default()
            }];
            let target_view = target_view.context("no view")?;
            let done = context.VideoProcessorBlt(&self.processor, &target_view, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            Ok(done?)
        }
    }
}

fn rect((x, y, w, h): (i32, i32, u32, u32)) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + w as i32,
        bottom: y + h as i32,
    }
}
