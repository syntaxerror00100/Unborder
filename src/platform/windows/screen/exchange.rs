//! A texture that two processes use in turn, so that pictures do not leave the graphics card.

use super::gpu::Gpu;
use crate::screen::Size;
use anyhow::{Result, bail};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Graphics::{
            Direct3D11::{ID3D11Device1, ID3D11Texture2D},
            Dxgi::{
                Common::DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SHARED_RESOURCE_READ,
                DXGI_SHARED_RESOURCE_WRITE, IDXGIKeyedMutex, IDXGIResource1,
            },
        },
    },
    core::{Interface, PCWSTR},
};

/// Whose turn it is with the texture.
#[derive(Clone, Copy)]
pub enum Turn {
    /// The one that captures.
    Helper = 0,
    /// The one that gets the pictures.
    Viewer = 1,
}

pub struct Exchange {
    /// Only for the one whose turn it is.
    pub texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
}

impl Exchange {
    /// It is the helper's turn first. The handle has no name, so only who gets it can open it.
    pub fn new(gpu: &Gpu, size: Size) -> Result<(Self, OwnedHandle)> {
        let texture = gpu.shareable(size, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        let access = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;
        let handle = unsafe {
            let resource: IDXGIResource1 = texture.cast()?;
            let handle = resource.CreateSharedHandle(None, access, PCWSTR::null())?;
            OwnedHandle::from_raw_handle(handle.0)
        };
        Ok((Self::with(texture)?, handle))
    }

    pub fn open(gpu: &Gpu, handle: &OwnedHandle) -> Result<Self> {
        let device: ID3D11Device1 = gpu.device.cast()?;
        Self::with(unsafe { device.OpenSharedResource1(HANDLE(handle.as_raw_handle())) }?)
    }

    fn with(texture: ID3D11Texture2D) -> Result<Self> {
        let mutex = texture.cast()?;
        Ok(Self { texture, mutex })
    }

    /// False if it is still the turn of the other one after this time. An error if that one is gone.
    /// While this waits, no other thread can use the device of the `Gpu`.
    pub fn take(&self, turn: Turn, wait: Duration) -> Result<bool> {
        // `AcquireSync` of the bindings says that all is well in both of these cases.
        let result = unsafe {
            let take = Interface::vtable(&self.mutex).AcquireSync;
            take(self.mutex.as_raw(), turn as u64, wait.as_millis() as u32)
        };
        match result.0 as u32 {
            code if code == WAIT_OBJECT_0.0 => Ok(true),
            code if code == WAIT_TIMEOUT.0 => Ok(false),
            code if code == WAIT_ABANDONED.0 => bail!("the other process is gone"),
            _ => bail!(windows::core::Error::from(result)),
        }
    }

    pub fn give(&self, to: Turn) -> Result<()> {
        Ok(unsafe { self.mutex.ReleaseSync(to as u64) }?)
    }
}

#[cfg(test)]
pub(in super::super) mod tests {
    use super::{
        super::tests::{SIZE, pattern, read},
        *,
    };
    use crate::platform::input::desktop;
    use std::thread;

    /// For what has to come. A busy computer may take much longer for it than usual.
    const LONG: Duration = Duration::from_secs(30);

    /// `None` on a computer without a graphics card.
    pub(in super::super::super) fn gpu() -> Option<Gpu> {
        Gpu::for_screen(desktop().screens.first()?).ok()
    }

    pub(in super::super::super) fn picture_of(gpu: &Gpu, pixels: &[u8]) -> ID3D11Texture2D {
        let picture = gpu.texture(SIZE, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
        let (data, row) = (pixels.as_ptr().cast(), SIZE.0 * 4);
        unsafe {
            gpu.context
                .UpdateSubresource(&picture, 0, None, data, row, 0)
        };
        picture
    }

    #[test]
    fn whose_turn_it_is_is_told_correctly() {
        let (Some(here), Some(there)) = (gpu(), gpu()) else {
            return;
        };
        const MOMENT: Duration = Duration::from_millis(20);
        let (helper, handle) = Exchange::new(&here, SIZE).unwrap();
        let viewer = Exchange::open(&there, &handle).unwrap();
        for step in 0..2 {
            assert!(!viewer.take(Turn::Viewer, MOMENT).unwrap());
            assert!(helper.take(Turn::Helper, LONG).unwrap());
            let pixels = pattern(step);
            let picture = picture_of(&here, &pixels);
            unsafe { here.context.CopyResource(&helper.texture, &picture) };
            helper.give(Turn::Viewer).unwrap();

            assert!(!helper.take(Turn::Helper, MOMENT).unwrap());
            assert!(viewer.take(Turn::Viewer, LONG).unwrap());
            assert!(read(&there, &viewer.texture) == pixels, "picture {step}");
            viewer.give(Turn::Helper).unwrap();
        }
    }

    /// It has crashed, or was ended. That is not the same as being late.
    #[test]
    fn it_is_an_error_if_the_other_one_is_gone() {
        let (Some(here), Some(there)) = (gpu(), gpu()) else {
            return;
        };
        let (helper, handle) = Exchange::new(&here, SIZE).unwrap();
        let viewer = Exchange::open(&there, &handle).unwrap();
        assert!(helper.take(Turn::Helper, LONG).unwrap());
        let leaving = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            drop((helper, here));
        });
        // It would not be one if this had waited in vain until the end.
        assert!(viewer.take(Turn::Viewer, LONG).is_err());
        leaving.join().unwrap();
    }
}
