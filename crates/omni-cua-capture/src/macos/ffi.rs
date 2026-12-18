//! Isolated macOS `ScreenCaptureKit` OS FFI boundary for `omni-cua-capture`
//! (`docs/03-engineering-harness.md` §2.1).
//!
//! This module is the ONLY place in `omni-cua-capture` where `unsafe` is permitted.
//! Every `unsafe` block carries an explicit `// SAFETY:` proof, pixel buffer locks use
//! RAII guards, and `SCStream` ownership lives exclusively on a dedicated manager thread
//! (zero `unsafe impl Send/Sync`).
#![allow(unsafe_code)]

use crate::latest_frame::LatestFrameSlot;
use crate::pipeline::{BgraFrameProcessor, CaptureError, FrameEncoding, compute_scaled_dimensions};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_graphics::{CGMainDisplayID, CGPreflightScreenCaptureAccess};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferIsPlanar,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_32BGRA, kCVReturnSuccess,
};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamOutput, SCStreamOutputType,
};
use omni_cua_protocol::StreamConfig;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

struct OutputIvars {
    processor: Mutex<BgraFrameProcessor>,
    slot: Arc<LatestFrameSlot>,
    started_at: Instant,
    stop_tx: Mutex<Option<mpsc::SyncSender<()>>>,
}

define_class!(
    // SAFETY: `CaptureOutputDelegate` subclasses `NSObject` with `AnyThread` thread safety;
    // all mutable ivars are protected by internal `Mutex` or `Arc` and never hold locks across
    // Obj-C callbacks or async boundaries.
    #[unsafe(super(NSObject))]
    #[thread_kind = AnyThread]
    #[ivars = OutputIvars]
    struct CaptureOutputDelegate;

    unsafe impl NSObjectProtocol for CaptureOutputDelegate {}

    unsafe impl SCStreamOutput for CaptureOutputDelegate {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output_sample_buffer(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            output_type: SCStreamOutputType,
        ) {
            if output_type != SCStreamOutputType::Screen {
                return;
            }
            self.handle_screen_sample(sample_buffer);
        }
    }

    unsafe impl SCStreamDelegate for CaptureOutputDelegate {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop_with_error(&self, _stream: &SCStream, _error: &NSError) {
            self.signal_disconnect();
        }
    }
);

struct PixelBufferLockGuard<'a> {
    buffer: &'a CVPixelBuffer,
    flags: CVPixelBufferLockFlags,
}

impl Drop for PixelBufferLockGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.buffer` was successfully locked with matching `self.flags` by
        // `CVPixelBufferLockBaseAddress` upon constructing this guard.
        unsafe {
            let _ = CVPixelBufferUnlockBaseAddress(self.buffer, self.flags);
        }
    }
}

impl CaptureOutputDelegate {
    fn new(
        stream_config: StreamConfig,
        encoding: FrameEncoding,
        slot: Arc<LatestFrameSlot>,
        stop_tx: mpsc::SyncSender<()>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars {
            processor: Mutex::new(BgraFrameProcessor::with_encoding(stream_config, encoding)),
            slot,
            started_at: Instant::now(),
            stop_tx: Mutex::new(Some(stop_tx)),
        });
        // SAFETY: `NSObject::init` is the designated initializer for our `NSObject` subclass.
        unsafe { msg_send![super(this), init] }
    }

    fn signal_disconnect(&self) {
        if let Ok(mut guard) = self.ivars().stop_tx.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.try_send(());
        }
    }

    fn handle_screen_sample(&self, sample_buffer: &CMSampleBuffer) {
        // SAFETY: `sample_buffer` is a valid `CMSampleBuffer` reference provided by
        // `ScreenCaptureKit` for the duration of this delegate callback.
        let is_valid = unsafe { sample_buffer.is_valid() };
        if !is_valid {
            return;
        }
        // SAFETY: `image_buffer` retains and returns the underlying `CVImageBuffer` (if any)
        // owned by `sample_buffer`; `CFRetained` releases it automatically on drop.
        let Some(image_buf) = (unsafe { sample_buffer.image_buffer() }) else {
            return;
        };
        let pixel_buf: &CVPixelBuffer = &image_buf;
        if CVPixelBufferIsPlanar(pixel_buf) {
            return;
        }
        let lock_flags = CVPixelBufferLockFlags::ReadOnly;
        // SAFETY: `pixel_buf` is a live retained `CVPixelBuffer`; locking with `ReadOnly`
        // pins its base address in memory until `PixelBufferLockGuard` unlocks it on drop.
        if unsafe { CVPixelBufferLockBaseAddress(pixel_buf, lock_flags) } != kCVReturnSuccess {
            return;
        }
        let _lock_guard = PixelBufferLockGuard {
            buffer: pixel_buf,
            flags: lock_flags,
        };

        let width = CVPixelBufferGetWidth(pixel_buf);
        let height = CVPixelBufferGetHeight(pixel_buf);
        let bytes_per_row = CVPixelBufferGetBytesPerRow(pixel_buf);
        let base_ptr = CVPixelBufferGetBaseAddress(pixel_buf);
        if base_ptr.is_null() || width == 0 || height == 0 || bytes_per_row == 0 {
            return;
        }
        let Some(total_bytes) = bytes_per_row.checked_mul(height) else {
            return;
        };
        let (Ok(w_u32), Ok(h_u32)) = (u32::try_from(width), u32::try_from(height)) else {
            return;
        };
        // SAFETY: `base_ptr` is non-null and pinned read-only by `_lock_guard` for at least
        // `bytes_per_row * height` contiguous bytes for the lifetime of this slice.
        let bgra = unsafe { std::slice::from_raw_parts(base_ptr.cast::<u8>(), total_bytes) };
        let ts_ms =
            u64::try_from(self.ivars().started_at.elapsed().as_millis()).unwrap_or(u64::MAX);

        let result = {
            let mut proc_guard = match self.ivars().processor.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            proc_guard.process_bgra(bgra, w_u32, h_u32, bytes_per_row, ts_ms)
        };

        match result {
            Ok(Some(captured)) => {
                let _ = self.ivars().slot.publish_captured(captured);
            }
            Ok(None) => {}
            Err(CaptureError::Disconnected(_)) => self.signal_disconnect(),
            Err(_) => {}
        }
    }
}

/// Checks macOS Screen Recording TCC authorization without popping a blocking system prompt.
pub(crate) fn is_screen_capture_authorized() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Active resident macOS `ScreenCaptureKit` capture handle.
///
/// Dropping this handle cleanly stops `SCStream` and drops the underlying `LatestFrameSlot` so
/// downstream `FrameReceiver` subscribers observe stream closure immediately.
#[derive(Debug)]
pub struct MacosScreenCapture {
    stop_tx: Option<mpsc::SyncSender<()>>,
    join_handle: Option<std::thread::JoinHandle<()>>,
}

impl MacosScreenCapture {
    /// Checks whether the current process holds macOS Screen Recording permission.
    pub fn is_screen_capture_authorized() -> bool {
        is_screen_capture_authorized()
    }

    /// Starts a resident hardware `ScreenCaptureKit` stream targeting the primary macOS display
    /// and feeding changed frames into `slot`.
    pub fn start(slot: LatestFrameSlot, config: StreamConfig) -> Result<Self, CaptureError> {
        Self::start_with_encoding(slot, config, FrameEncoding::Png)
    }

    /// Starts a resident hardware `ScreenCaptureKit` stream using the requested [`FrameEncoding`].
    pub fn start_with_encoding(
        slot: LatestFrameSlot,
        config: StreamConfig,
        encoding: FrameEncoding,
    ) -> Result<Self, CaptureError> {
        if !is_screen_capture_authorized() {
            return Err(CaptureError::PermissionDenied(
                "macOS Screen Recording permission is required \
                 (System Settings -> Privacy & Security -> Screen & System Audio Recording)"
                    .to_string(),
            ));
        }
        match Self::start_once(slot, config.clone(), encoding) {
            Ok(cap) => Ok(cap),
            Err((CaptureError::Unavailable(_), Some(returned_slot))) => {
                std::thread::sleep(Duration::from_millis(250));
                Self::start_once(returned_slot, config, encoding).map_err(|(e, _)| e)
            }
            Err((err, _)) => Err(err),
        }
    }

    fn start_once(
        slot: LatestFrameSlot,
        config: StreamConfig,
        encoding: FrameEncoding,
    ) -> Result<Self, (CaptureError, Option<LatestFrameSlot>)> {
        let (ready_tx, ready_rx) =
            mpsc::sync_channel::<Result<(), (CaptureError, Option<LatestFrameSlot>)>>(1);
        let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
        let delegate_stop_tx = stop_tx.clone();

        let join_handle = std::thread::Builder::new()
            .name("omni-cua-macos-capture".to_string())
            .spawn(move || {
                run_capture_manager(slot, config, encoding, ready_tx, delegate_stop_tx, stop_rx);
            })
            .map_err(|err| {
                (
                    CaptureError::Unavailable(format!(
                        "failed spawning capture manager thread: {err}"
                    )),
                    None,
                )
            })?;

        let outer_timeout = STARTUP_TIMEOUT
            .saturating_mul(2)
            .saturating_add(STOP_TIMEOUT)
            .saturating_add(Duration::from_secs(2));
        match ready_rx.recv_timeout(outer_timeout) {
            Ok(Ok(())) => Ok(Self {
                stop_tx: Some(stop_tx),
                join_handle: Some(join_handle),
            }),
            Ok(Err((err, maybe_slot))) => {
                let _ = join_handle.join();
                Err((err, maybe_slot))
            }
            Err(_) => {
                let _ = stop_tx.try_send(());
                Err((
                    CaptureError::Unavailable(
                        "timed out starting macOS ScreenCaptureKit stream".to_string(),
                    ),
                    None,
                ))
            }
        }
    }

    /// Stops the active capture stream and waits for clean teardown.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.try_send(());
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for MacosScreenCapture {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn fetch_shareable_display() -> Result<Retained<SCDisplay>, CaptureError> {
    let (tx, rx) = mpsc::sync_channel::<Result<Retained<SCDisplay>, CaptureError>>(1);
    let tx_cell = Mutex::new(Some(tx));
    let main_id = CGMainDisplayID();

    let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        let result = if !err.is_null() {
            // SAFETY: `err` is verified non-null and valid for the callback duration.
            let desc = unsafe { (&*err).localizedDescription().to_string() };
            Err(CaptureError::Unavailable(format!(
                "SCShareableContent failed: {desc}"
            )))
        } else if content.is_null() {
            Err(CaptureError::Unavailable(
                "SCShareableContent returned null content".to_string(),
            ))
        } else {
            // SAFETY: `content` is verified non-null and valid for the callback duration.
            let displays = unsafe { (&*content).displays() };
            let mut chosen: Option<Retained<SCDisplay>> = None;
            for idx in 0..displays.count() {
                let d = displays.objectAtIndex(idx);
                // SAFETY: `d` is a valid retained `SCDisplay` from the shareable content array.
                if unsafe { d.displayID() } == main_id {
                    chosen = Some(d);
                    break;
                }
                if chosen.is_none() {
                    chosen = Some(d);
                }
            }
            chosen.ok_or_else(|| {
                CaptureError::Unavailable("no shareable macOS display found".to_string())
            })
        };

        if let Ok(mut guard) = tx_cell.lock()
            && let Some(sender) = guard.take()
        {
            let _ = sender.send(result);
        }
    });

    // SAFETY: `block` is a valid `RcBlock` retained by `ScreenCaptureKit` until invoked.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false,
            true,
            &block,
        );
    }

    rx.recv_timeout(STARTUP_TIMEOUT).map_err(|_| {
        CaptureError::Unavailable("timed out querying macOS SCShareableContent".to_string())
    })?
}

fn run_capture_manager(
    slot: LatestFrameSlot,
    config: StreamConfig,
    encoding: FrameEncoding,
    ready_tx: mpsc::SyncSender<Result<(), (CaptureError, Option<LatestFrameSlot>)>>,
    delegate_stop_tx: mpsc::SyncSender<()>,
    stop_rx: mpsc::Receiver<()>,
) {
    let display = match fetch_shareable_display() {
        Ok(d) => d,
        Err(err) => {
            let _ = ready_tx.send(Err((err, Some(slot))));
            return;
        }
    };

    // SAFETY: `display` is a valid retained `SCDisplay` returned by `SCShareableContent`.
    let (src_w, src_h) = unsafe {
        let w = u32::try_from(display.width()).unwrap_or(1280).max(1);
        let h = u32::try_from(display.height()).unwrap_or(800).max(1);
        (w, h)
    };
    let (cap_w, cap_h) =
        compute_scaled_dimensions(src_w, src_h, config.max_long_edge).unwrap_or((src_w, src_h));
    let fps = i32::from(config.target_fps.clamp(1, 60));

    // SAFETY: `SCStreamConfiguration::new` allocates a default ScreenCaptureKit config object;
    // setter calls configure bounded dimensions, BGRA pixel format, and frame interval.
    let sc_config = unsafe {
        let cfg = SCStreamConfiguration::new();
        cfg.setWidth(usize::try_from(cap_w).unwrap_or(1280));
        cfg.setHeight(usize::try_from(cap_h).unwrap_or(800));
        cfg.setMinimumFrameInterval(CMTime::new(1, fps));
        cfg.setPixelFormat(kCVPixelFormatType_32BGRA);
        cfg.setQueueDepth(3);
        cfg.setShowsCursor(true);
        cfg
    };

    let empty_windows = NSArray::new();
    // SAFETY: `display` and `empty_windows` are valid Objective-C objects for initializing a
    // full-display `SCContentFilter`.
    let filter = unsafe {
        SCContentFilter::initWithDisplay_excludingWindows(
            SCContentFilter::alloc(),
            &display,
            &empty_windows,
        )
    };

    let slot_arc = Arc::new(slot);
    let delegate =
        CaptureOutputDelegate::new(config, encoding, Arc::clone(&slot_arc), delegate_stop_tx);
    let delegate_proto = ProtocolObject::from_ref(&*delegate);
    // SAFETY: `filter`, `sc_config`, and `delegate_proto` are valid Objective-C objects;
    // `delegate` stays retained for the full lifetime of `stream` below.
    let stream = unsafe {
        SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &sc_config,
            Some(delegate_proto),
        )
    };

    let queue = DispatchQueue::new("com.omni-cua.capture.sck", DispatchQueueAttr::SERIAL);
    let output_proto = ProtocolObject::from_ref(&*delegate);
    // SAFETY: `output_proto` implements `SCStreamOutput` and `queue` is a valid serial GCD queue.
    let add_res = unsafe {
        stream.addStreamOutput_type_sampleHandlerQueue_error(
            output_proto,
            SCStreamOutputType::Screen,
            Some(&queue),
        )
    };
    if let Err(err) = add_res {
        drop(stream);
        drop(delegate);
        let returned = Arc::try_unwrap(slot_arc).ok();
        let _ = ready_tx.send(Err((
            CaptureError::Unavailable(format!(
                "SCStream addStreamOutput failed: {}",
                err.localizedDescription()
            )),
            returned,
        )));
        return;
    }

    let (start_tx, start_rx) = mpsc::sync_channel::<Result<(), CaptureError>>(1);
    let start_cell = Mutex::new(Some(start_tx));
    let start_block = RcBlock::new(move |err: *mut NSError| {
        let res = if err.is_null() {
            Ok(())
        } else {
            // SAFETY: `err` is verified non-null and valid for the callback duration.
            let desc = unsafe { (&*err).localizedDescription().to_string() };
            Err(CaptureError::Unavailable(format!(
                "SCStream startCapture failed: {desc}"
            )))
        };
        if let Ok(mut guard) = start_cell.lock()
            && let Some(sender) = guard.take()
        {
            let _ = sender.send(res);
        }
    });

    // SAFETY: `start_block` is a valid `RcBlock` retained by `ScreenCaptureKit` until completion.
    unsafe {
        stream.startCaptureWithCompletionHandler(Some(&start_block));
    }

    match start_rx.recv_timeout(STARTUP_TIMEOUT) {
        Ok(Ok(())) => {
            let _ = ready_tx.send(Ok(()));
        }
        Ok(Err(err)) => {
            detach_stream_output(&stream, output_proto, &queue);
            drop(stream);
            drop(delegate);
            let returned = Arc::try_unwrap(slot_arc).ok();
            let _ = ready_tx.send(Err((err, returned)));
            return;
        }
        Err(_) => {
            stop_stream_gracefully(&stream, output_proto, &queue);
            drop(stream);
            drop(delegate);
            let returned = Arc::try_unwrap(slot_arc).ok();
            let _ = ready_tx.send(Err((
                CaptureError::Unavailable(
                    "timed out waiting for SCStream startCapture completion".to_string(),
                ),
                returned,
            )));
            return;
        }
    }

    // Keep stream alive until caller calls `stop()` / `Drop` or delegate reports disconnect.
    let _ = stop_rx.recv();
    stop_stream_gracefully(&stream, output_proto, &queue);
}

fn detach_stream_output(
    stream: &SCStream,
    output_proto: &ProtocolObject<dyn SCStreamOutput>,
    queue: &DispatchQueue,
) {
    // SAFETY: Removing output before draining `queue` and dropping `delegate` ensures no further
    // callbacks are dispatched.
    let _ =
        unsafe { stream.removeStreamOutput_type_error(output_proto, SCStreamOutputType::Screen) };
    // Drain any in-flight callback currently executing on the serial output queue before
    // `run_capture_manager` drops `delegate` and `slot`.
    queue.exec_sync(|| {});
}

fn stop_stream_gracefully(
    stream: &SCStream,
    output_proto: &ProtocolObject<dyn SCStreamOutput>,
    queue: &DispatchQueue,
) {
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
    let done_cell = Mutex::new(Some(done_tx));
    let stop_block = RcBlock::new(move |_err: *mut NSError| {
        if let Ok(mut guard) = done_cell.lock()
            && let Some(sender) = guard.take()
        {
            let _ = sender.send(());
        }
    });
    // SAFETY: `stream` is still alive and `stop_block` is a valid `RcBlock`.
    unsafe {
        stream.stopCaptureWithCompletionHandler(Some(&stop_block));
    }
    let _ = done_rx.recv_timeout(STOP_TIMEOUT);
    detach_stream_output(stream, output_proto, queue);
}
