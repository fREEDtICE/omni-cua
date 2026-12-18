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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
struct CaptureControlState {
    stopped: bool,
    pending_switch: Option<(u32, mpsc::SyncSender<Result<(), CaptureError>>)>,
}

#[derive(Debug)]
struct CaptureControl {
    state: Mutex<CaptureControlState>,
    cvar: Condvar,
}

impl CaptureControl {
    fn new() -> Self {
        Self {
            state: Mutex::new(CaptureControlState {
                stopped: false,
                pending_switch: None,
            }),
            cvar: Condvar::new(),
        }
    }

    fn request_stop(&self) {
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        st.stopped = true;
        // Dropping any pending reply sender immediately wakes waiting callers with Disconnected.
        let _ = st.pending_switch.take();
        self.cvar.notify_all();
    }

    fn request_switch(
        &self,
        display_id: u32,
    ) -> Result<mpsc::Receiver<Result<(), CaptureError>>, CaptureError> {
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if st.stopped {
            return Err(CaptureError::Disconnected(
                "capture stream is already stopped".to_string(),
            ));
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<(), CaptureError>>(1);
        st.pending_switch = Some((display_id, reply_tx));
        self.cvar.notify_all();
        Ok(reply_rx)
    }

    fn wait_next_switch(&self) -> Option<(u32, mpsc::SyncSender<Result<(), CaptureError>>)> {
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        loop {
            if st.stopped {
                let _ = st.pending_switch.take();
                return None;
            }
            if let Some(req) = st.pending_switch.take() {
                return Some(req);
            }
            st = match self.cvar.wait(st) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    }
}

struct SuppressFramesGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> SuppressFramesGuard<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self { flag }
    }
}

impl Drop for SuppressFramesGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

struct OutputIvars {
    processor: Mutex<BgraFrameProcessor>,
    slot: Arc<LatestFrameSlot>,
    started_at: Instant,
    control: Arc<CaptureControl>,
    suppress_frames: AtomicBool,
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
        control: Arc<CaptureControl>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars {
            processor: Mutex::new(BgraFrameProcessor::with_encoding(stream_config, encoding)),
            slot,
            started_at: Instant::now(),
            control,
            suppress_frames: AtomicBool::new(false),
        });
        // SAFETY: `NSObject::init` is the designated initializer for our `NSObject` subclass.
        unsafe { msg_send![super(this), init] }
    }

    fn reset_for_display_switch(&self) {
        let mut proc_guard = match self.ivars().processor.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        proc_guard.reset_for_display_switch();
    }

    fn suppress_frames_guard(&self) -> SuppressFramesGuard<'_> {
        SuppressFramesGuard::new(&self.ivars().suppress_frames)
    }

    fn signal_disconnect(&self) {
        self.ivars().control.request_stop();
    }

    fn handle_screen_sample(&self, sample_buffer: &CMSampleBuffer) {
        if self.ivars().suppress_frames.load(Ordering::SeqCst) {
            return;
        }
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
    control: Arc<CaptureControl>,
    join_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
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
        Self::start_for_display_with_encoding(slot, config, encoding, None)
    }

    /// Starts a resident hardware `ScreenCaptureKit` stream targeting `target_display_id`
    /// (`None` selects the macOS primary display) using the requested [`FrameEncoding`].
    pub fn start_for_display_with_encoding(
        slot: LatestFrameSlot,
        config: StreamConfig,
        encoding: FrameEncoding,
        target_display_id: Option<u32>,
    ) -> Result<Self, CaptureError> {
        if !is_screen_capture_authorized() {
            return Err(CaptureError::PermissionDenied(
                "macOS Screen Recording permission is required \
                 (System Settings -> Privacy & Security -> Screen & System Audio Recording)"
                    .to_string(),
            ));
        }
        match Self::start_once(slot, config.clone(), encoding, target_display_id) {
            Ok(cap) => Ok(cap),
            Err((CaptureError::Unavailable(_), Some(returned_slot))) => {
                std::thread::sleep(Duration::from_millis(250));
                Self::start_once(returned_slot, config, encoding, target_display_id)
                    .map_err(|(e, _)| e)
            }
            Err((err, _)) => Err(err),
        }
    }

    /// In-place hot-switches this single active `SCStream` to `display_id` via
    /// `updateContentFilter` + `updateConfiguration`, resetting the L1 diff gate so the new
    /// display immediately emits a fresh keyframe without tearing down the session.
    pub fn switch_display(&self, display_id: u32) -> Result<(), CaptureError> {
        let reply_rx = self.control.request_switch(display_id)?;
        let switch_timeout = STARTUP_TIMEOUT
            .saturating_mul(2)
            .saturating_add(Duration::from_secs(1));
        match reply_rx.recv_timeout(switch_timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(CaptureError::Disconnected(
                "macOS capture stream stopped or superseded during display switch".to_string(),
            )),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(CaptureError::Unavailable(format!(
                "timed out hot-switching macOS capture stream to display {display_id}"
            ))),
        }
    }

    fn start_once(
        slot: LatestFrameSlot,
        config: StreamConfig,
        encoding: FrameEncoding,
        target_display_id: Option<u32>,
    ) -> Result<Self, (CaptureError, Option<LatestFrameSlot>)> {
        let (ready_tx, ready_rx) =
            mpsc::sync_channel::<Result<(), (CaptureError, Option<LatestFrameSlot>)>>(1);
        let control = Arc::new(CaptureControl::new());
        let manager_control = Arc::clone(&control);

        let join_handle = std::thread::Builder::new()
            .name("omni-cua-macos-capture".to_string())
            .spawn(move || {
                run_capture_manager(
                    slot,
                    config,
                    encoding,
                    target_display_id,
                    ready_tx,
                    manager_control,
                );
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
                control,
                join_handle: Mutex::new(Some(join_handle)),
            }),
            Ok(Err((err, maybe_slot))) => {
                let _ = join_handle.join();
                Err((err, maybe_slot))
            }
            Err(_) => {
                control.request_stop();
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
    pub fn stop(self) {
        self.stop_in_place();
    }

    /// Idempotent `&self` teardown: infallibly signals stop (never blocked by queued switches)
    /// and waits for the manager thread to stop `SCStream` and exit.
    pub fn stop_in_place(&self) {
        self.control.request_stop();
        let handle = {
            let mut guard = match self.join_handle.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.take()
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl Drop for MacosScreenCapture {
    fn drop(&mut self) {
        self.stop_in_place();
    }
}

fn fetch_shareable_display(
    target_display_id: Option<u32>,
) -> Result<Retained<SCDisplay>, CaptureError> {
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
            let wanted_id = target_display_id.unwrap_or(main_id);
            for idx in 0..displays.count() {
                let d = displays.objectAtIndex(idx);
                // SAFETY: `d` is a valid retained `SCDisplay` from the shareable content array.
                if unsafe { d.displayID() } == wanted_id {
                    chosen = Some(d);
                    break;
                }
                if target_display_id.is_none() && chosen.is_none() {
                    chosen = Some(d);
                }
            }
            chosen.ok_or_else(|| match target_display_id {
                Some(id) => {
                    CaptureError::Unavailable(format!("shareable macOS display {id} not found"))
                }
                None => CaptureError::Unavailable("no shareable macOS display found".to_string()),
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

fn build_filter_and_config(
    display: &SCDisplay,
    config: &StreamConfig,
) -> (Retained<SCContentFilter>, Retained<SCStreamConfiguration>) {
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
            display,
            &empty_windows,
        )
    };
    (filter, sc_config)
}

fn run_completion_op<F>(op_name: &str, invoke: F) -> Result<(), CaptureError>
where
    F: FnOnce(&RcBlock<dyn Fn(*mut NSError)>),
{
    let (tx, rx) = mpsc::sync_channel::<Result<(), CaptureError>>(1);
    let cell = Mutex::new(Some(tx));
    let label = op_name.to_string();
    let block = RcBlock::new(move |err: *mut NSError| {
        let res = if err.is_null() {
            Ok(())
        } else {
            // SAFETY: `err` is verified non-null and valid for the callback duration.
            let desc = unsafe { (&*err).localizedDescription().to_string() };
            Err(CaptureError::Unavailable(format!(
                "SCStream {label} failed: {desc}"
            )))
        };
        if let Ok(mut guard) = cell.lock()
            && let Some(sender) = guard.take()
        {
            let _ = sender.send(res);
        }
    });
    invoke(&block);
    rx.recv_timeout(STARTUP_TIMEOUT).map_err(|_| {
        CaptureError::Unavailable(format!(
            "timed out waiting for SCStream {op_name} completion"
        ))
    })?
}

fn apply_display_switch(
    stream: &SCStream,
    delegate: &CaptureOutputDelegate,
    queue: &DispatchQueue,
    config: &StreamConfig,
    display_id: u32,
) -> Result<(), CaptureError> {
    let display = fetch_shareable_display(Some(display_id))?;
    let (new_filter, new_cfg) = build_filter_and_config(&display, config);
    // Suppress outgoing frames across filter + config transition so neither trailing old-display
    // frames nor stretched intermediate-aspect frames leak into LatestFrameSlot.
    let _suppress = delegate.suppress_frames_guard();
    run_completion_op("updateContentFilter", |block| {
        // SAFETY: `stream`, `new_filter`, and `block` are valid Objective-C objects.
        unsafe {
            stream.updateContentFilter_completionHandler(&new_filter, Some(block));
        }
    })?;
    if let Err(err) = run_completion_op("updateConfiguration", |block| {
        // SAFETY: `stream`, `new_cfg`, and `block` are valid Objective-C objects.
        unsafe {
            stream.updateConfiguration_completionHandler(&new_cfg, Some(block));
        }
    }) {
        // Filter already moved to the target display while configuration failed: stop the stream
        // fail-closed so capture and action driver can never silently operate on split displays.
        delegate.signal_disconnect();
        return Err(CaptureError::Disconnected(format!(
            "capture stopped after partial display switch failure: {err}"
        )));
    }
    // Drain any queued pre-switch frames on the serial GCD queue, then reset L1 reference so the
    // very first frame of the newly active display emits as a fresh keyframe.
    queue.exec_sync(|| {});
    delegate.reset_for_display_switch();
    Ok(())
}

fn run_capture_manager(
    slot: LatestFrameSlot,
    config: StreamConfig,
    encoding: FrameEncoding,
    target_display_id: Option<u32>,
    ready_tx: mpsc::SyncSender<Result<(), (CaptureError, Option<LatestFrameSlot>)>>,
    control: Arc<CaptureControl>,
) {
    let display = match fetch_shareable_display(target_display_id) {
        Ok(d) => d,
        Err(err) => {
            let _ = ready_tx.send(Err((err, Some(slot))));
            return;
        }
    };
    let (filter, sc_config) = build_filter_and_config(&display, &config);

    let slot_arc = Arc::new(slot);
    let delegate = CaptureOutputDelegate::new(
        config.clone(),
        encoding,
        Arc::clone(&slot_arc),
        Arc::clone(&control),
    );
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

    match run_completion_op("startCapture", |block| {
        // SAFETY: `block` is a valid `RcBlock` retained by `ScreenCaptureKit` until completion.
        unsafe {
            stream.startCaptureWithCompletionHandler(Some(block));
        }
    }) {
        Ok(()) => {
            let _ = ready_tx.send(Ok(()));
        }
        Err(err) => {
            stop_stream_gracefully(&stream, output_proto, &queue);
            drop(stream);
            drop(delegate);
            let returned = Arc::try_unwrap(slot_arc).ok();
            let _ = ready_tx.send(Err((err, returned)));
            return;
        }
    }

    while let Some((display_id, reply)) = control.wait_next_switch() {
        let res = apply_display_switch(&stream, &delegate, &queue, &config, display_id);
        let _ = reply.send(res);
    }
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
