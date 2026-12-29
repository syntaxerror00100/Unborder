//! Turning pictures into H.264 and back, with the encoder and decoder of the graphics card.

use super::{
    super::input,
    gpu::Gpu,
    libraries::{self, Media},
};
use crate::{
    log,
    screen::{MAX_ENCODED, Size, USUAL_RATE, bit_rate},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::VecDeque,
    fmt,
    mem::ManuallyDrop,
    ptr::{null_mut, slice_from_raw_parts},
    sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::E_NOTIMPL,
        Graphics::{
            Direct3D11::{D3D11_MAP_READ, ID3D11Device, ID3D11Texture2D},
            Dxgi::Common::DXGI_FORMAT_NV12,
        },
        Media::MediaFoundation::*,
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            Variant::VARIANT,
        },
    },
    core::{GUID, Interface, Ref, implement},
};

/// An encoder that has not answered by then holds the picture back until the next one.
const PATIENCE: Duration = Duration::from_millis(40);
/// An encoder that takes this long is broken.
const TOO_LONG: Duration = Duration::from_millis(500);
/// How many pictures an encoder may be working on. Whoever makes them needs one more than this
/// plus the one that is being made, so that none is overwritten while it is still read.
pub const MAX_PENDING: usize = 3;
/// Times are counted in units of 100 nanoseconds. Encoders may round them a little.
const ROUNDING: i64 = 10_000;

pub struct Encoder {
    transform: IMFTransform,
    control: Option<ICodecAPI>,
    /// Encoders on a graphics card work on their own and report what happens.
    events: Option<Receiver<MF_EVENT_TYPE>>,
    /// How many pictures it is ready to take, if it works on its own.
    wanted: u32,
    /// For encoders on the processor, which cannot read from the graphics card.
    copy: Option<ID3D11Texture2D>,
    size: Size,
    /// How many pictures per second it has been made for.
    pub rate: u32,
    start: Instant,
    /// The times of the pictures that it is working on.
    pending: VecDeque<i64>,
    /// Results for earlier pictures are of no use any more.
    wanted_from: i64,
    pub patience: Duration,
    _manager: IMFDXGIDeviceManager,
}

impl Encoder {
    /// Falls back to fewer pictures per second if the graphics card cannot do it, and then to the
    /// processor.
    pub fn new(gpu: &Gpu, size: Size, rate: u32) -> Result<Self> {
        let blank = gpu.texture(size, DXGI_FORMAT_NV12)?;
        let try_out = |candidate: IMFActivate, rate| {
            let transform = unsafe { candidate.ActivateObject::<IMFTransform>()? };
            let mut encoder = Self::with(gpu, size, rate, transform, true)?;
            // Some only fail once they get a picture.
            let mut ready = encoder.encode(gpu, &blank, true)?;
            while ready.is_empty() {
                let answered = encoder.next_event(TOO_LONG, &mut ready)?;
                ensure!(answered, "the encoder does not respond");
            }
            ensure!(is_complete(&ready[0]), "the encoder ignores requests");
            Ok(encoder)
        };
        let slower = (rate > USUAL_RATE).then_some(USUAL_RATE);
        for rate in [Some(rate), slower].into_iter().flatten() {
            for candidate in libraries::hardware_encoders(&gpu.adapter())? {
                match try_out(candidate, rate) {
                    Ok(encoder) => {
                        log!("encoding on the graphics card, up to {rate} pictures per second");
                        return Ok(encoder);
                    }
                    Err(e) => log!("an encoder of the graphics card does not work: {e:#}"),
                }
            }
        }
        // It has other things to do, so it does not get more than the usual.
        let rate = rate.min(USUAL_RATE);
        log!("encoding on the processor, up to {rate} pictures per second");
        Self::on_processor(gpu, size, rate)
    }

    pub fn on_processor(gpu: &Gpu, size: Size, rate: u32) -> Result<Self> {
        let transform =
            unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)? };
        Self::with(gpu, size, rate, transform, false).context("starting the encoder")
    }

    fn with(
        gpu: &Gpu,
        size: Size,
        rate: u32,
        transform: IMFTransform,
        on_card: bool,
    ) -> Result<Self> {
        let manager = libraries::device_manager(&gpu.device)?;
        unsafe {
            let is_independent = transform.GetAttributes().is_ok_and(|a| {
                a.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0
                    && a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).is_ok()
            });
            if on_card {
                let manager = manager.as_raw() as usize;
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager)?;
            }

            let control = transform.cast::<ICodecAPI>().ok();
            let bits = bit_rate(size, rate);
            let set = |what: &GUID, value: VARIANT| {
                // Not every encoder knows every option, and all of them work without.
                let _ = control.as_ref().map(|c| c.SetValue(what, &value));
            };
            let steady = eAVEncCommonRateControlMode_CBR.0 as u32;
            set(&CODECAPI_AVEncCommonRateControlMode, steady.into());
            set(&CODECAPI_AVEncCommonMeanBitRate, bits.into());
            set(&CODECAPI_AVLowLatencyMode, true.into());
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
            // Nothing gets lost on the way, so complete pictures are only needed on request.
            set(&CODECAPI_AVEncMPVGOPSize, (rate * 60).into());

            let output = video_type(MFVideoFormat_H264, size, rate)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bits)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            transform.SetOutputType(0, &output, 0)?;
            transform.SetInputType(0, &video_type(MFVideoFormat_NV12, size, rate)?, 0)?;

            let events = is_independent.then(|| listen(&transform)).transpose()?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let copy = (!on_card).then(|| gpu.readable(size, DXGI_FORMAT_NV12));
            Ok(Self {
                transform,
                control,
                events,
                wanted: 0,
                copy: copy.transpose()?,
                size,
                rate,
                start: Instant::now(),
                pending: VecDeque::new(),
                wanted_from: 0,
                patience: PATIENCE,
                _manager: manager,
            })
        }
    }

    /// Returns what is ready. That is usually this picture, but an encoder may also hold it
    /// back until the next one. `complete` makes one that does not need any before it, and drops
    /// those that were held back.
    pub fn encode(
        &mut self,
        gpu: &Gpu,
        picture: &ID3D11Texture2D,
        complete: bool,
    ) -> Result<Vec<Vec<u8>>> {
        let buffer = match &self.copy {
            None => libraries::texture_buffer(picture)?,
            Some(copy) => read(gpu, picture, copy, self.size)?,
        };
        let mut ready = vec![];
        unsafe {
            let length = self.size.0 * self.size.1 * 3 / 2;
            buffer.SetCurrentLength(length)?;
            let sample = libraries::sample_of(&buffer)?;
            sample.SetSampleDuration(10_000_000 / self.rate as i64)?;

            if self.events.is_some() {
                // Whatever was too late the last time. Taken now, it is not mistaken for the
                // answer to this picture, which would then be late as well, and so on.
                while self.next_event(Duration::ZERO, &mut ready)? {}
                while self.wanted == 0 || self.pending.len() >= MAX_PENDING {
                    let answered = self.next_event(TOO_LONG, &mut ready)?;
                    ensure!(answered, "the encoder does not respond");
                }
            }
            let time = (self.start.elapsed().as_nanos() / 100) as i64;
            sample.SetSampleTime(time)?;
            if complete {
                if let Some(control) = &self.control {
                    control.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &1u32.into())?;
                }
                self.wanted_from = time;
                ready.clear();
            }
            self.transform.ProcessInput(0, &sample, 0)?;
            self.pending.push_back(time);
        }
        if self.events.is_none() {
            while self.take(&mut ready)? {}
            return Ok(ready);
        }
        self.wanted -= 1;
        let given_up = Instant::now() + self.patience;
        let before = ready.len();
        while ready.len() == before {
            let left = given_up.saturating_duration_since(Instant::now());
            if !self.next_event(left, &mut ready)? {
                break;
            }
        }
        while self.next_event(Duration::ZERO, &mut ready)? {}
        Ok(ready)
    }

    /// False if nothing happened for that long.
    fn next_event(&mut self, wait: Duration, ready: &mut Vec<Vec<u8>>) -> Result<bool> {
        let events = self.events.as_ref().context("no events")?;
        match events.recv_timeout(wait) {
            Ok(event) if event == METransformNeedInput => self.wanted += 1,
            Ok(event) if event == METransformHaveOutput => _ = self.take(ready)?,
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => return Ok(false),
            Err(RecvTimeoutError::Disconnected) => bail!("the encoder has stopped"),
        }
        Ok(true)
    }

    /// Waits until it has done what it got. An encoder that goes sooner may still use itself for a
    /// moment, and the program crashes. Neither a flush nor a drain is enough. False if it does not
    /// respond.
    fn finish(&mut self) -> bool {
        let start = Instant::now();
        while self.events.is_some() && !self.pending.is_empty() {
            let left = TOO_LONG.saturating_sub(start.elapsed());
            let answered = self.next_event(left, &mut vec![]).unwrap_or(false);
            if !answered || left.is_zero() {
                return false;
            }
        }
        true
    }

    /// False if there was nothing to take.
    fn take(&mut self, ready: &mut Vec<Vec<u8>>) -> Result<bool> {
        let sample = match process_output(&self.transform)? {
            Output::Sample(sample) => sample,
            Output::Nothing => return Ok(false),
            Output::NewType => {
                unsafe {
                    let new = self.transform.GetOutputAvailableType(0, 0)?;
                    self.transform.SetOutputType(0, &new, 0)?;
                }
                return Ok(true);
            }
        };
        let time = unsafe { sample.GetSampleTime() }.map_or(i64::MAX, |t| t + ROUNDING);
        // Encoders may skip pictures, but never change their order.
        self.pending.retain(|t| *t > time);
        if time < self.wanted_from {
            return Ok(true);
        }
        let mut data = unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut bytes, mut length) = (null_mut(), 0);
            buffer.Lock(&mut bytes, None, Some(&mut length))?;
            let data = (*slice_from_raw_parts(bytes, length as usize)).to_vec();
            buffer.Unlock()?;
            data
        };
        // Some encoders keep the description of the video to themselves.
        if has_unit(&data, COMPLETE_PICTURE) && !has_unit(&data, DESCRIPTION) {
            data.splice(0..0, self.description()?);
        }
        ready.push(data);
        Ok(true)
    }

    fn description(&self) -> Result<Vec<u8>> {
        unsafe {
            let output = self.transform.GetOutputCurrentType(0)?;
            let mut data = vec![0; output.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
            output.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut data, None)?;
            Ok(data)
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // Otherwise it and its events would keep each other alive. That is just right for one that
        // does not respond: to end it would mean to wait for it, however long that takes.
        if self.finish()
            && let Ok(transform) = self.transform.cast::<IMFShutdown>()
        {
            let _ = unsafe { transform.Shutdown() };
        }
    }
}

/// Copies a picture from the graphics card to memory.
fn read(
    gpu: &Gpu,
    picture: &ID3D11Texture2D,
    copy: &ID3D11Texture2D,
    (w, h): Size,
) -> Result<IMFMediaBuffer> {
    let (w, h) = (w as usize, h as usize);
    let buffer = libraries::memory_buffer(w * h * 3 / 2)?;
    unsafe {
        gpu.context.CopyResource(copy, picture);
        let mut mapped = Default::default();
        gpu.context
            .Map(copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let mut bytes = null_mut();
        let locked = buffer.Lock(&mut bytes, None, None);
        if locked.is_ok() {
            // Brightness for every pixel, followed by colors for every second row.
            for y in 0..h * 3 / 2 {
                let from = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
                from.copy_to_nonoverlapping(bytes.add(y * w), w);
            }
        }
        gpu.context.Unmap(copy, 0);
        locked?;
        buffer.Unlock()?;
    }
    Ok(buffer)
}

pub struct Decoder {
    transform: IMFTransform,
    _manager: IMFDXGIDeviceManager,
    /// Has to be the last one to go. With the last one of the program, the media functions end.
    _media: Media,
}

/// A decoded picture. It is one of several in the same texture.
pub struct Decoded {
    pub texture: ID3D11Texture2D,
    pub slice: u32,
    /// The decoder does not use it for another picture while this exists.
    _sample: IMFSample,
}

/// The device is safe to use on several threads (see `Gpu`), and so is everything it makes.
unsafe impl Send for Decoded {}

impl Decoder {
    /// Works best with pictures of this size, but takes others, too.
    pub fn new(device: &ID3D11Device, size: Size) -> Result<Self> {
        let media = Media::start()?;
        let manager = libraries::device_manager(device)?;
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            transform.GetAttributes()?.SetUINT32(&MF_LOW_LATENCY, 1)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            // It takes pictures as fast as they come, whatever it is told here.
            transform.SetInputType(0, &video_type(MFVideoFormat_H264, size, USUAL_RATE)?, 0)?;
            // From here on, this is all there is. So nothing outlives `_media` if something fails.
            let decoder = Self {
                transform,
                _manager: manager,
                _media: media,
            };
            decoder.choose_output()?;
            let begin = MFT_MESSAGE_NOTIFY_BEGIN_STREAMING;
            decoder.transform.ProcessMessage(begin, 0)?;
            Ok(decoder)
        }
    }

    fn choose_output(&self) -> Result<()> {
        unsafe {
            for i in 0.. {
                let output = self.transform.GetOutputAvailableType(0, i)?;
                if output.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    // The decoder is about to make room for many pictures, which can take more
                    // than a gigabyte if they are huge.
                    let size = output.GetUINT64(&MF_MT_FRAME_SIZE)?;
                    let (w, h) = ((size >> 32) as u32, size as u32);
                    let is_right = w <= MAX_ENCODED.0 && h <= MAX_ENCODED.1;
                    ensure!(is_right, "the video is larger than any that is ever sent");
                    return Ok(self.transform.SetOutputType(0, &output, 0)?);
                }
            }
        }
        bail!("no usable format")
    }

    /// Returns the newest picture that is ready.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Decoded>> {
        if data.is_empty() {
            return Ok(None);
        }
        unsafe {
            let buffer = libraries::memory_buffer(data.len())?;
            let mut bytes = null_mut();
            buffer.Lock(&mut bytes, None, None)?;
            bytes.copy_from_nonoverlapping(data.as_ptr(), data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = libraries::sample_of(&buffer)?;
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        let (mut newest, mut changes) = (None, 0);
        loop {
            match process_output(&self.transform)? {
                Output::Sample(sample) => newest = Some(sample),
                Output::NewType => {
                    changes += 1;
                    ensure!(changes < 10, "the decoder does not come to an end");
                    self.choose_output()?;
                }
                Output::Nothing => break,
            }
        }
        newest.map(Decoded::new).transpose()
    }
}

/// A decoder on a thread of its own.
///
/// There are damaged videos that the decoder of Windows never comes back from. Whoever shows a
/// screen has to be able to take it away again then, instead of waiting forever, too.
pub struct PatientDecoder {
    pictures: Sender<Vec<u8>>,
    results: Receiver<Result<Option<Decoded>>>,
}

/// The decoder has not come back. Neither has its thread, and nothing can be done about it, so it
/// is not a good idea to try the same again.
#[derive(Debug)]
pub struct Stuck;

impl fmt::Display for Stuck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "its video has stopped the decoder of Windows")
    }
}

impl std::error::Error for Stuck {}

impl PatientDecoder {
    pub fn new(gpu: &Gpu, size: Size) -> Result<Self> {
        struct Sendable(ID3D11Device);
        unsafe impl Send for Sendable {} // See `Decoded`.
        let device = Sendable(gpu.device.clone());
        let (pictures, inbox) = channel::<Vec<u8>>();
        let (done, results) = channel();
        let run = move || {
            input::raise_thread_priority();
            let device = device;
            let mut decoder = match Decoder::new(&device.0, size) {
                Ok(decoder) => decoder,
                Err(e) => return drop(done.send(Err(e))),
            };
            let mut result = Ok(None);
            while done.send(result).is_ok() {
                let Ok(picture) = inbox.recv() else { break };
                result = decoder.decode(&picture);
            }
        };
        thread::Builder::new()
            .name("screen-decoder".into())
            .spawn(run)?;
        let decoder = Self { pictures, results };
        decoder.result()?;
        Ok(decoder)
    }

    /// Returns the newest picture that is ready. Fails with `Stuck` if there is no answer.
    pub fn decode(&mut self, picture: Vec<u8>) -> Result<Option<Decoded>> {
        self.pictures
            .send(picture)
            .context("the decoder has stopped")?;
        self.result()
    }

    fn result(&self) -> Result<Option<Decoded>> {
        /// Even the very first picture takes less than a tenth of this.
        const TOO_LONG: Duration = Duration::from_secs(5);
        match self.results.recv_timeout(TOO_LONG) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(Stuck.into()),
            Err(RecvTimeoutError::Disconnected) => bail!("the decoder has stopped"),
        }
    }
}

impl Decoded {
    fn new(sample: IMFSample) -> Result<Self> {
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            let buffer: IMFDXGIBuffer = buffer
                .cast()
                .context("this graphics card cannot decode the video")?;
            let mut texture = None::<ID3D11Texture2D>;
            buffer.GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())?;
            Ok(Self {
                texture: texture.context("no texture")?,
                slice: buffer.GetSubresourceIndex()?,
                _sample: sample,
            })
        }
    }
}

enum Output {
    Sample(IMFSample),
    Nothing,
    /// The type of the output has to be chosen again.
    NewType,
}

fn process_output(transform: &IMFTransform) -> Result<Output> {
    unsafe {
        let info = transform.GetOutputStreamInfo(0)?;
        let brings_own = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32;
        let sample = if info.dwFlags & brings_own == 0 {
            let buffer = libraries::memory_buffer(info.cbSize as usize)?;
            Some(libraries::sample_of(&buffer)?)
        } else {
            None
        };
        let mut output = [MFT_OUTPUT_DATA_BUFFER {
            pSample: ManuallyDrop::new(sample),
            ..Default::default()
        }];
        let mut status = 0;
        let result = transform.ProcessOutput(0, &mut output, &mut status);
        let sample = ManuallyDrop::take(&mut output[0].pSample);
        drop(ManuallyDrop::take(&mut output[0].pEvents));
        match result {
            Ok(()) => Ok(sample.map_or(Output::Nothing, Output::Sample)),
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Output::Nothing),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Output::NewType),
            Err(e) => Err(e.into()),
        }
    }
}

fn video_type(format: GUID, (w, h): Size, rate: u32) -> windows::core::Result<IMFMediaType> {
    let pair = |a: u32, b: u32| (a as u64) << 32 | b as u64;
    let kind = libraries::media_type()?;
    unsafe {
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        kind.SetGUID(&MF_MT_SUBTYPE, &format)?;
        kind.SetUINT64(&MF_MT_FRAME_SIZE, pair(w, h))?;
        kind.SetUINT64(&MF_MT_FRAME_RATE, pair(rate, 1))?;
        kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        let whole_pictures = MFVideoInterlace_Progressive.0 as u32;
        kind.SetUINT32(&MF_MT_INTERLACE_MODE, whole_pictures)?;
    }
    Ok(kind)
}

/// Passes on what an encoder reports, in the order it happens.
fn listen(transform: &IMFTransform) -> Result<Receiver<MF_EVENT_TYPE>> {
    let source: IMFMediaEventGenerator = transform.cast()?;
    let (seen, events) = channel();
    let listener = Listener {
        source: source.clone(),
        seen,
    };
    let listener: IMFAsyncCallback = listener.into();
    unsafe { source.BeginGetEvent(&listener, None)? };
    Ok(events)
}

#[implement(IMFAsyncCallback)]
struct Listener {
    source: IMFMediaEventGenerator,
    seen: Sender<MF_EVENT_TYPE>,
}

impl IMFAsyncCallback_Impl for Listener_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, result: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        use windows::core::IUnknownImpl;
        unsafe {
            let event = self.source.EndGetEvent(result.ok()?)?;
            let kind = MF_EVENT_TYPE(event.GetType()? as i32);
            if self.seen.send(kind).is_ok() {
                let me: IMFAsyncCallback = self.to_interface();
                self.source.BeginGetEvent(&me, None)?;
            }
        }
        Ok(())
    }
}

/// Kinds of units that an H.264 stream consists of.
const COMPLETE_PICTURE: u8 = 5;
const DESCRIPTION: u8 = 7;

/// Whether this can be decoded without any picture before it.
pub fn is_complete(data: &[u8]) -> bool {
    has_unit(data, COMPLETE_PICTURE) && has_unit(data, DESCRIPTION)
}

/// Every unit begins with two or three zeros, a one, and its kind.
fn has_unit(data: &[u8], kind: u8) -> bool {
    data.windows(4)
        .any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1F == kind)
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            super::wide,
            tests::{SIZE, gpu, gpu_alone, passes_alone},
        },
        *,
    };
    use std::sync::mpsc::sync_channel;
    use windows_sys::Win32::System::{
        LibraryLoader::{
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            GetModuleFileNameW, GetModuleHandleExW, GetModuleHandleW,
        },
        Threading::{GetCurrentProcess, GetProcessAffinityMask, SetProcessAffinityMask},
    };

    #[test]
    fn units_are_recognised() {
        let data = [0, 0, 0, 1, 0x67, 9, 9, 0, 0, 1, 0x65, 9];
        assert!(has_unit(&data, DESCRIPTION) && has_unit(&data, COMPLETE_PICTURE));
        assert!(!has_unit(&data[7..], DESCRIPTION));
        assert!(!has_unit(&[], DESCRIPTION));
    }

    /// The encoder of the graphics card would crash the program.
    #[test]
    fn an_encoder_does_not_go_while_it_is_at_work() {
        passes_alone("codec::tests::encoders_go_with_something_left_to_do");
    }

    /// An encoder that does not respond stays, and needs its library when everything else is gone.
    #[test]
    fn no_library_goes_with_the_last_screen() {
        passes_alone("codec::tests::only_the_libraries_stay");
    }

    #[test]
    #[ignore = "only runs in a process that the test above has started"]
    fn only_the_libraries_stay() {
        let Some(gpu) = gpu_alone() else { return };
        let media = Media::start().unwrap();
        let decoder = Decoder::new(&gpu.device, SIZE).unwrap();
        let mut encoder = Encoder::new(&gpu, SIZE, 60).unwrap();
        let libraries = [&decoder.transform, &encoder.transform].map(library_of);
        // It has nothing to do any more, and only seems not to respond.
        let (_says, nothing) = channel();
        if encoder.events.is_some() {
            (encoder.events, encoder.pending) = (Some(nothing), [0].into());
        }
        drop((decoder, encoder));
        drop(media);
        let is_gone = |name: &&String| unsafe { GetModuleHandleW(wide(name).as_ptr()) }.is_null();
        let gone: Vec<_> = libraries.iter().filter(is_gone).collect();
        println!("these have been in use: {libraries:?}");
        assert!(gone.is_empty(), "not loaded any more: {gone:?}");
    }

    /// The path of the library that its functions are in.
    fn library_of(object: &IMFTransform) -> String {
        let (mut library, mut path) = (null_mut(), vec![0; 1000]);
        let how =
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        let length = unsafe {
            let functions = *object.as_raw().cast::<*const u16>();
            assert_ne!(GetModuleHandleExW(how, functions, &mut library), 0);
            GetModuleFileNameW(library, path.as_mut_ptr(), path.len() as u32)
        };
        String::from_utf16(&path[..length as usize]).unwrap()
    }

    /// Whoever needs the next one waits for that.
    #[test]
    fn an_encoder_that_does_not_respond_can_go_soon() {
        if gpu().is_none() {
            return;
        }
        let takes = |events: Receiver<MF_EVENT_TYPE>| {
            let (done, took) = channel();
            thread::spawn(move || {
                let (gpu, _media) = gpu().unwrap();
                let mut encoder = Encoder::on_processor(&gpu, SIZE, 60).unwrap();
                (encoder.events, encoder.pending) = (Some(events), [0].into());
                let start = Instant::now();
                drop(encoder);
                let _ = done.send(start.elapsed());
            });
            took.recv_timeout(60 * TOO_LONG).expect("it never goes")
        };
        let mut silent = vec![];
        let says_nothing = || {
            let (says, events) = channel();
            silent.push(says);
            events
        };
        // Again and again, but there is never anything to take.
        let says_it_is_ready = || {
            let (says, events) = sync_channel(1000);
            thread::spawn(move || while says.send(METransformHaveOutput).is_ok() {});
            events
        };
        let has_ended = || channel().1;
        // A busy computer may be slow at any time, but not every time.
        let goes_within = |limit, mut events: Box<dyn FnMut() -> _>| {
            assert!((0..10).any(|_| takes(events()) < limit), "{limit:?}");
        };
        goes_within(TOO_LONG * 3 / 2, Box::new(says_nothing));
        goes_within(TOO_LONG * 3 / 2, Box::new(says_it_is_ready));
        goes_within(TOO_LONG / 2, Box::new(has_ended));
    }

    /// The system waits for it before it ends it, and that has no limit.
    #[test]
    fn an_encoder_that_does_not_respond_is_not_ended() {
        let Some((gpu, _media)) = gpu() else { return };
        for responds in [true, false] {
            let mut encoder = Encoder::new(&gpu, SIZE, 60).unwrap();
            if encoder.events.is_none() {
                return eprintln!("skipped: no encoder on this graphics card");
            }
            let transform = encoder.transform.clone();
            let (_says, nothing) = channel();
            if !responds {
                (encoder.events, encoder.pending) = (Some(nothing), [0].into());
            }
            drop(encoder);
            let transform: IMFShutdown = transform.cast().unwrap();
            let has_ended = unsafe { transform.GetShutdownStatus() };
            println!("{responds}: {has_ended:?}");
            assert_eq!(has_ended.is_ok(), responds);
            let _ = unsafe { transform.Shutdown() };
        }
    }

    /// Otherwise it would be waited for in the end.
    #[test]
    fn a_picture_that_is_refused_is_not_pending() {
        let Some((gpu, _media)) = gpu() else { return };
        let mut encoder = Encoder::on_processor(&gpu, SIZE, 60).unwrap();
        // As if it worked on its own, but nobody takes what is ready. It wants nothing more then.
        let (_says, nothing) = channel();
        (encoder.events, encoder.wanted) = (Some(nothing), 2);
        encoder.patience = Duration::ZERO;
        let video = gpu.texture(SIZE, DXGI_FORMAT_NV12).unwrap();
        encoder.encode(&gpu, &video, true).unwrap();
        assert!(encoder.encode(&gpu, &video, true).is_err());
        assert_eq!(encoder.pending.len(), 1);
    }

    #[test]
    #[ignore = "only runs in a process that the test above has started"]
    fn encoders_go_with_something_left_to_do() {
        /// The tests after this one get all processors again.
        struct Back(usize);
        impl Drop for Back {
            fn drop(&mut self) {
                unsafe { SetProcessAffinityMask(GetCurrentProcess(), self.0) };
            }
        }
        let Some(gpu) = gpu_alone() else { return };
        // The thread that sends a screen has this priority, too. On a single processor, the encoder
        // is always the one that is too late then, and not only once in a hundred times.
        input::raise_thread_priority();
        let (mut processors, mut all) = (0, 0);
        let _back = unsafe {
            let me = GetCurrentProcess();
            assert_ne!(GetProcessAffinityMask(me, &mut processors, &mut all), 0);
            let one = processors & processors.wrapping_neg();
            assert_ne!(SetProcessAffinityMask(me, one), 0);
            Back(processors)
        };
        let video = gpu.texture(SIZE, DXGI_FORMAT_NV12).unwrap();
        for _ in 0..10 {
            // What a studio has, and lets go of in this order.
            let media = Media::start().unwrap();
            let mut encoder = Encoder::new(&gpu, SIZE, 60).unwrap();
            if encoder.events.is_none() {
                return eprintln!("skipped: no encoder on this graphics card");
            }
            encoder.patience = Duration::ZERO;
            encoder.encode(&gpu, &video, true).unwrap();
            assert_eq!(encoder.pending.len(), 1);
            drop(encoder);
            drop(media);
        }
    }
}
