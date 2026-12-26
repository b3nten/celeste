//! Full-duplex speakerphone audio for macOS using Apple's VoiceProcessingIO.
//!
//! The Voice-Processing I/O audio unit runs acoustic echo cancellation on the
//! microphone uplink, using the audio rendered through its output bus as the
//! reference. Both directions use mono 48 kHz `f32` streams.
//!
//! The caller is responsible for microphone authorization and for choosing the
//! system default devices (VoiceProcessingIO follows the default input/output
//! devices on its own). No device or session is configured here.
//!
//! Real-time contract: the two AudioUnit callbacks never allocate, lock, log or
//! block. They only touch their own callback context and the shared `failed`
//! atomic. The user closures are called on CoreAudio's real-time threads and
//! must uphold the same contract.

use std::ffi::c_void;
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use coreaudio::audio_unit::audio_format::LinearPcmFlags;
use coreaudio::audio_unit::{AudioUnit, Element, IOType, SampleFormat, Scope, StreamFormat};
use objc2_audio_toolbox::{
    AURenderCallbackStruct, AudioUnit as RawAudioUnit, AudioUnitRender, AudioUnitRenderActionFlags,
    kAUVoiceIOProperty_BypassVoiceProcessing, kAudioOutputUnitProperty_EnableIO,
    kAudioOutputUnitProperty_SetInputCallback, kAudioUnitErr_InvalidParameter,
    kAudioUnitErr_TooManyFramesToProcess, kAudioUnitProperty_MaximumFramesPerSlice,
    kAudioUnitProperty_SetRenderCallback,
};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList, AudioTimeStamp};

/// Sample rate of both mono `f32` directions.
const SAMPLE_RATE: u32 = 48_000;
/// Maximum frames in one render slice. Also the size of the input scratch
/// buffer, so the input callback can never need to grow it on a realtime thread.
const MAX_FRAMES: usize = 4096;

type InputCallback = Box<dyn FnMut(&[f32]) + Send + 'static>;
type OutputCallback = Box<dyn FnMut(&mut [f32]) + Send + 'static>;

/// State owned by the input callback. The `audio_unit` handle is only used to
/// pull echo-cancelled microphone data with `AudioUnitRender`.
struct InputCtx {
    input: InputCallback,
    failed: Arc<AtomicBool>,
    audio_unit: RawAudioUnit,
    /// Fixed-size destination for `AudioUnitRender`; never resized in the callback.
    scratch: Box<[f32]>,
}

/// State owned by the output render callback.
struct OutputCtx {
    output: OutputCallback,
    failed: Arc<AtomicBool>,
}

/// RAII handle for the running VoiceProcessingIO unit.
///
/// Dropping it stops, uninitializes and disposes the audio unit before the
/// callback contexts are freed (see `Drop`).
struct Stream {
    audio_unit: Option<AudioUnit>,
    input: Box<InputCtx>,
    output: Box<OutputCtx>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        // AudioUnit::drop calls AudioOutputUnitStop, AudioUnitUninitialize and
        // AudioComponentInstanceDispose. Drop the unit here, while the callback
        // contexts are still alive; CoreAudio synchronizes with its render
        // thread(s) during stop/dispose, so no callback can still be running
        // when `input` and `output` are dropped below.
        drop(self.audio_unit.take());
    }
}

/// Open the system-default VoiceProcessingIO unit for full-duplex mono 48 kHz
/// `f32` audio with Apple's acoustic echo cancellation active.
///
/// `input` is called on a CoreAudio realtime thread with echo-cancelled
/// microphone samples. `output` is called on a CoreAudio realtime thread and
/// must fill every sample it is given. Neither callback may allocate, lock or
/// block. A render failure or panic in either callback sets `failed` to `true`
/// and silences subsequent output; the caller should drop the returned handle.
///
/// The returned handle keeps the stream running until it is dropped. Setup
/// errors are returned as `anyhow::Error` with the failing step as context.
pub(super) fn open(
    input: impl FnMut(&[f32]) + Send + 'static,
    output: impl FnMut(&mut [f32]) + Send + 'static,
    failed: Arc<AtomicBool>,
) -> Result<impl Sized> {
    let mut audio_unit = AudioUnit::new_uninitialized(IOType::VoiceProcessingIO)
        .context("failed to create VoiceProcessingIO audio unit")?;

    // Bus 0 (element 0) is output; bus 1 (element 1) is input.
    let enable: u32 = 1;
    audio_unit
        .set_property(
            kAudioOutputUnitProperty_EnableIO,
            Scope::Input,
            Element::Input,
            Some(&enable),
        )
        .context("failed to enable VoiceProcessingIO input bus")?;
    audio_unit
        .set_property(
            kAudioOutputUnitProperty_EnableIO,
            Scope::Output,
            Element::Output,
            Some(&enable),
        )
        .context("failed to enable VoiceProcessingIO output bus")?;

    // 0 activates VoiceProcessingIO's processing (AEC) for the microphone
    // uplink; 1 would bypass it. AGC is left at Apple's default (enabled).
    let bypass: u32 = 0;
    audio_unit
        .set_property(
            kAUVoiceIOProperty_BypassVoiceProcessing,
            Scope::Global,
            Element::Output,
            Some(&bypass),
        )
        .context("failed to keep VoiceProcessingIO voice processing enabled")?;

    let max_frames = MAX_FRAMES as u32;
    audio_unit
        .set_property(
            kAudioUnitProperty_MaximumFramesPerSlice,
            Scope::Global,
            Element::Output,
            Some(&max_frames),
        )
        .context("failed to set VoiceProcessingIO maximum frames per slice")?;

    let format = StreamFormat {
        sample_rate: f64::from(SAMPLE_RATE),
        sample_format: SampleFormat::F32,
        flags: LinearPcmFlags::IS_FLOAT | LinearPcmFlags::IS_PACKED,
        channels: 1,
    };
    // Microphone uplink: input bus 1, output scope -> the app's input callback.
    audio_unit
        .set_stream_format(format, Scope::Output, Element::Input)
        .context("failed to set VoiceProcessingIO microphone format")?;
    // Speaker downlink: the app's output callback -> output bus 0, input scope.
    audio_unit
        .set_stream_format(format, Scope::Input, Element::Output)
        .context("failed to set VoiceProcessingIO speaker format")?;

    let raw_unit: RawAudioUnit = *audio_unit.as_ref();
    // Build the RAII guard before installing callbacks: every error path below
    // then disposes the AudioUnit before either callback context is freed.
    let mut stream = Stream {
        audio_unit: Some(audio_unit),
        input: Box::new(InputCtx {
            input: Box::new(input),
            failed: failed.clone(),
            audio_unit: raw_unit,
            scratch: vec![0.0f32; MAX_FRAMES].into_boxed_slice(),
        }),
        output: Box::new(OutputCtx {
            output: Box::new(output),
            failed,
        }),
    };

    // The refcons point at the Box allocations owned by `stream`; moving
    // `stream` later does not move those allocations.
    let input_refcon = (&mut *stream.input as *mut InputCtx).cast::<c_void>();
    let output_refcon = (&mut *stream.output as *mut OutputCtx).cast::<c_void>();
    let input_callback = AURenderCallbackStruct {
        inputProc: Some(input_proc),
        inputProcRefCon: input_refcon,
    };
    let output_callback = AURenderCallbackStruct {
        inputProc: Some(output_proc),
        inputProcRefCon: output_refcon,
    };

    let unit = stream
        .audio_unit
        .as_mut()
        .context("VoiceProcessingIO audio unit was not created")?;
    unit.set_property(
        kAudioOutputUnitProperty_SetInputCallback,
        Scope::Global,
        Element::Output,
        Some(&input_callback),
    )
    .context("failed to install VoiceProcessingIO input callback")?;
    unit.set_property(
        kAudioUnitProperty_SetRenderCallback,
        Scope::Input,
        Element::Output,
        Some(&output_callback),
    )
    .context("failed to install VoiceProcessingIO render callback")?;
    unit.initialize()
        .context("failed to initialize VoiceProcessingIO audio unit")?;
    unit.start()
        .context("failed to start VoiceProcessingIO audio unit")?;

    Ok(stream)
}

/// Zero the first buffer of an output buffer list. Used only on the failure
/// path when the expected interleaved-mono layout is not present.
///
/// SAFETY: `list` must be a valid `AudioBufferList` supplied by CoreAudio for
/// the duration of the callback, and `mBuffers[0]` must be initialized when
/// `mNumberBuffers > 0`.
unsafe fn zero_first_buffer(list: &mut AudioBufferList) {
    if list.mNumberBuffers == 0 {
        return;
    }
    let buffer = &mut list.mBuffers[0];
    if !buffer.mData.is_null() && buffer.mDataByteSize > 0 {
        // SAFETY: CoreAudio guarantees `mData` points to `mDataByteSize` bytes.
        unsafe {
            ptr::write_bytes(buffer.mData.cast::<u8>(), 0, buffer.mDataByteSize as usize);
        }
    }
}

/// Render callback for output bus 0. CoreAudio calls this on a realtime thread
/// with a buffer list in the interleaved mono `f32` format configured above.
///
/// SAFETY: `ref_con` is the `OutputCtx` pointer installed by `open`; CoreAudio
/// owns `io_data` for the duration of the call.
unsafe extern "C-unwind" fn output_proc(
    ref_con: NonNull<c_void>,
    _action_flags: NonNull<AudioUnitRenderActionFlags>,
    _time_stamp: NonNull<AudioTimeStamp>,
    _bus_number: u32,
    num_frames: u32,
    io_data: *mut AudioBufferList,
) -> i32 {
    // SAFETY: `ref_con` points to the heap-allocated `OutputCtx` owned by
    // `Stream`. `Stream::drop` disposes the AudioUnit before freeing it, so the
    // context is alive for the entire callback. Only this callback accesses it.
    let OutputCtx { output, failed } = unsafe { &mut *ref_con.cast::<OutputCtx>().as_ptr() };

    let frames = num_frames as usize;
    if frames == 0 {
        return 0;
    }
    if io_data.is_null() {
        failed.store(true, Ordering::Release);
        return kAudioUnitErr_InvalidParameter;
    }
    // SAFETY: CoreAudio supplies a valid, initialized buffer list for this
    // callback; it is not retained past the callback.
    let list = unsafe { &mut *io_data };
    let expected_bytes = match frames.checked_mul(size_of::<f32>()) {
        Some(bytes) if bytes <= u32::MAX as usize => bytes,
        _ => {
            failed.store(true, Ordering::Release);
            // SAFETY: `list` is valid for the callback.
            unsafe { zero_first_buffer(list) };
            return 0;
        }
    };
    let valid = list.mNumberBuffers == 1
        && list.mBuffers[0].mNumberChannels == 1
        && !list.mBuffers[0].mData.is_null()
        && (list.mBuffers[0].mDataByteSize as usize) >= expected_bytes;
    if !valid {
        // We configured interleaved mono f32; anything else means the stream is
        // not usable. Report it and play silence rather than touching a
        // mismatched buffer.
        failed.store(true, Ordering::Release);
        // SAFETY: `list` is valid for the callback.
        unsafe { zero_first_buffer(list) };
        return 0;
    }

    let data = list.mBuffers[0].mData.cast::<f32>();
    // SAFETY: `data` is non-null, aligned for f32, and points to at least
    // `frames * size_of::<f32>()` bytes for the duration of the callback.
    let samples = unsafe { slice::from_raw_parts_mut(data, frames) };

    if failed.load(Ordering::Acquire) {
        samples.fill(0.0);
        return 0;
    }

    // A panic must not unwind into CoreAudio. On a normal call `catch_unwind`
    // does not allocate; if the closure panics, flag the stream and silence it.
    if catch_unwind(AssertUnwindSafe(|| (*output)(&mut *samples))).is_err() {
        failed.store(true, Ordering::Release);
        samples.fill(0.0);
    }
    0
}

/// Input callback for input bus 1. CoreAudio passes a null `io_data` here; the
/// echo-cancelled microphone data must be pulled with `AudioUnitRender` into
/// our preallocated buffer.
///
/// SAFETY: `ref_con` is the `InputCtx` pointer installed by `open`; the action
/// flags and timestamp are CoreAudio-owned and valid for this callback.
unsafe extern "C-unwind" fn input_proc(
    ref_con: NonNull<c_void>,
    action_flags: NonNull<AudioUnitRenderActionFlags>,
    time_stamp: NonNull<AudioTimeStamp>,
    _bus_number: u32,
    num_frames: u32,
    _io_data: *mut AudioBufferList,
) -> i32 {
    // SAFETY: as in `output_proc`: the context is owned by `Stream`, which
    // disposes the AudioUnit before freeing it, and only this callback accesses it.
    let InputCtx {
        input,
        failed,
        audio_unit,
        scratch,
    } = unsafe { &mut *ref_con.cast::<InputCtx>().as_ptr() };

    if failed.load(Ordering::Acquire) {
        return 0;
    }
    let frames = num_frames as usize;
    if frames == 0 {
        return 0;
    }
    if frames > scratch.len() {
        failed.store(true, Ordering::Release);
        return kAudioUnitErr_TooManyFramesToProcess;
    }
    let bytes = match frames.checked_mul(size_of::<f32>()) {
        Some(bytes) if bytes <= u32::MAX as usize => bytes as u32,
        _ => {
            failed.store(true, Ordering::Release);
            return kAudioUnitErr_TooManyFramesToProcess;
        }
    };

    let data = scratch.as_mut_ptr();
    let mut buffer_list = AudioBufferList {
        mNumberBuffers: 1,
        mBuffers: [AudioBuffer {
            mNumberChannels: 1,
            mDataByteSize: bytes,
            mData: data.cast::<c_void>(),
        }],
    };
    // SAFETY: `audio_unit` is the valid instance owned by `Stream`; `buffer_list`
    // points to `scratch`, which is large enough for `frames` mono f32 samples
    // and outlives this call. Bus 1 is the VoiceProcessingIO input bus.
    let status = unsafe {
        AudioUnitRender(
            *audio_unit,
            action_flags.as_ptr(),
            time_stamp,
            1,
            num_frames,
            NonNull::from(&mut buffer_list),
        )
    };
    if status != 0 {
        failed.store(true, Ordering::Release);
        return status;
    }

    let buffer = &buffer_list.mBuffers[0];
    let written_frames = (buffer.mDataByteSize as usize) / size_of::<f32>();
    if buffer_list.mNumberBuffers != 1
        || buffer.mNumberChannels != 1
        || written_frames > frames
        || written_frames > scratch.len()
    {
        failed.store(true, Ordering::Release);
        return 0;
    }
    if written_frames == 0 {
        return 0;
    }

    let samples = &scratch[..written_frames];
    if catch_unwind(AssertUnwindSafe(|| (*input)(samples))).is_err() {
        failed.store(true, Ordering::Release);
    }
    0
}
