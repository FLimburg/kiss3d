//! Display thread: shows frames on the display without blocking the render thread.
//!
//! The render thread hands over the mapped GPU readback buffer itself (4 bytes per pixel,
//! padded rows); this thread reads it, converts it to the display's XRGB8888 layout where
//! needed, copies it into a dumb buffer and sets the CRTC. Reading the mapped memory is
//! the expensive part on a Raspberry Pi 4 (it is uncached), doing it here keeps it, and
//! the per-pixel work, off the render thread. The readback buffer goes back to the render
//! thread's pool as soon as the frame is copied.

use super::card::Card;
use super::error::DrmError;
use crate::window::MappedReadback;
use drm::buffer::Buffer;
use drm::control::dumbbuffer::DumbBuffer;
use drm::control::{connector, crtc, framebuffer, Device as ControlDevice, Mode};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// A frame to display.
pub struct DisplayCommand {
    /// The mapped frame: 4 bytes per pixel, rows from top to bottom, padded rows, in
    /// B, G, R, A or R, G, B, A order (see its layout). Dropping it hands the buffer back.
    pub readback: MappedReadback,
}

/// Where and how the display thread shows frames.
pub struct DisplayThreadConfig {
    pub connector: connector::Handle,
    pub crtc: crtc::Handle,
    pub mode: Mode,
}

/// What the display thread spent its time on, summed over `frames` shown frames.
#[derive(Debug, Default, Clone, Copy)]
pub struct WorkerTimes {
    pub frames: u32,
    /// Waiting for the render thread to send a frame.
    pub idle: Duration,
    /// Reading the readback buffer and writing the dumb buffer.
    pub copy: Duration,
    /// `set_crtc`.
    pub set_crtc: Duration,
}

/// [`WorkerTimes`] shared with the render thread.
#[derive(Default)]
struct WorkerStats {
    frames: AtomicU32,
    idle_ns: AtomicU64,
    copy_ns: AtomicU64,
    set_crtc_ns: AtomicU64,
}

impl WorkerStats {
    fn add(&self, idle: Duration, copy: Duration, set_crtc: Duration) {
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.idle_ns
            .fetch_add(idle.as_nanos() as u64, Ordering::Relaxed);
        self.copy_ns
            .fetch_add(copy.as_nanos() as u64, Ordering::Relaxed);
        self.set_crtc_ns
            .fetch_add(set_crtc.as_nanos() as u64, Ordering::Relaxed);
    }

    /// The sums since the last call.
    fn take(&self) -> WorkerTimes {
        WorkerTimes {
            frames: self.frames.swap(0, Ordering::Relaxed),
            idle: Duration::from_nanos(self.idle_ns.swap(0, Ordering::Relaxed)),
            copy: Duration::from_nanos(self.copy_ns.swap(0, Ordering::Relaxed)),
            set_crtc: Duration::from_nanos(self.set_crtc_ns.swap(0, Ordering::Relaxed)),
        }
    }
}

/// Owns the worker thread that presents frames.
pub struct DisplayThread {
    stats: Arc<WorkerStats>,
    /// Bounded channel (capacity 1): the render thread can queue one frame
    /// while the worker presents another, and blocks beyond that.
    sender: Option<SyncSender<DisplayCommand>>,
    thread_handle: Option<JoinHandle<()>>,
}

impl DisplayThread {
    /// Starts the display thread. `width` and `height` are the display size in pixels.
    ///
    /// The scan-out buffers are created here, so that a device that cannot provide
    /// them is reported to the caller instead of failing on the worker thread.
    pub fn new(
        card: Card,
        config: DisplayThreadConfig,
        width: u32,
        height: u32,
    ) -> Result<Self, DrmError> {
        let front = ScanoutBuffer::create(&card, width, height)?;
        let back = match ScanoutBuffer::create(&card, width, height) {
            Ok(back) => back,
            Err(e) => {
                front.destroy(&card);
                return Err(e);
            }
        };

        // What the display showed before, to put back when the thread ends.
        let saved_crtc = match card.get_crtc(config.crtc) {
            Ok(info) => Some(info),
            Err(e) => {
                log::warn!("Could not save the current CRTC state: {}", e);
                None
            }
        };

        let (sender, receiver) = sync_channel(1);
        let stats = Arc::new(WorkerStats::default());
        let worker_stats = Arc::clone(&stats);

        let thread_handle = thread::spawn(move || {
            Self::display_worker(
                card,
                config,
                receiver,
                worker_stats,
                front,
                back,
                width,
                saved_crtc,
            );
        });

        log::info!("Display thread started with bounded channel (capacity 1)");

        Ok(DisplayThread {
            stats,
            sender: Some(sender),
            thread_handle: Some(thread_handle),
        })
    }

    /// What the worker did since the last call.
    pub fn take_stats(&self) -> WorkerTimes {
        self.stats.take()
    }

    /// Queues a frame for display.
    ///
    /// Blocks while the worker is still presenting the previous frame and one more
    /// is already queued, which gives natural backpressure. Fails once the worker
    /// has stopped (for example after a panic).
    pub fn send_frame(&self, command: DisplayCommand) -> Result<(), DrmError> {
        match &self.sender {
            Some(sender) => sender
                .send(command)
                .map_err(|_| DrmError::DisplayThreadStopped),
            None => Err(DrmError::DisplayThreadStopped),
        }
    }

    fn display_worker(
        card: Card,
        config: DisplayThreadConfig,
        receiver: Receiver<DisplayCommand>,
        stats: Arc<WorkerStats>,
        mut front: ScanoutBuffer,
        mut back: ScanoutBuffer,
        width: u32,
        saved_crtc: Option<crtc::Info>,
    ) {
        log::debug!("Display worker thread started");

        // Double-buffered: the two buffers are alternated every frame.
        let mut use_front = true;

        // One row of XRGB pixels, converted in cached memory before the copy: the
        // mapped dumb buffer is typically uncached memory, slow for scattered writes.
        let mut row = vec![0u8; width as usize * 4];

        // Time spent per activity, logged on shutdown: a worker that is mostly idle is
        // not what limits the frame rate.
        let mut frames = 0u32;
        let (mut idle, mut copy, mut set_crtc) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
        // `set_crtc` fails on every frame once it fails at all (e.g. after losing DRM
        // master), so only the first failure is logged at error level.
        let mut set_crtc_failed = false;

        loop {
            let wait_start = Instant::now();
            let Ok(command) = receiver.recv() else {
                break;
            };
            let waited = wait_start.elapsed();
            idle += waited;

            let target = if use_front { &mut front } else { &mut back };

            let copy_start = Instant::now();
            let copied =
                Self::copy_to_dumb_buffer(&card, &mut target.dumb_buffer, &command, &mut row);
            // Hand the readback buffer back right away, the render thread may be waiting
            // for it.
            drop(command);
            if let Err(e) = copied {
                log::error!("Display worker: failed to copy to dumb buffer: {}", e);
                continue;
            }
            let copy_time = copy_start.elapsed();
            copy += copy_time;

            let set_crtc_start = Instant::now();
            let shown = match card.set_crtc(
                config.crtc,
                Some(target.framebuffer),
                (0, 0),
                &[config.connector],
                Some(config.mode),
            ) {
                Ok(()) => true,
                Err(e) => {
                    // A permission error here usually means another process took over
                    // the display (DRM master was lost).
                    let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
                        " (DRM master may have been taken by another process)"
                    } else {
                        ""
                    };
                    if set_crtc_failed {
                        log::debug!("Display worker: set_crtc failed: {}{}", e, hint);
                    } else {
                        log::error!("Display worker: set_crtc failed: {}{}", e, hint);
                        set_crtc_failed = true;
                    }
                    false
                }
            };
            let set_crtc_time = set_crtc_start.elapsed();
            set_crtc += set_crtc_time;

            // Only a buffer that went on screen changes which one is free to write
            // next: after a failure the other buffer is still the one being shown.
            if shown {
                stats.add(waited, copy_time, set_crtc_time);
                frames += 1;
                use_front = !use_front;
            }
        }
        log::debug!("Display worker: channel closed, exiting");
        if frames > 0 {
            let avg_ms = |d: Duration| d.as_secs_f64() * 1000.0 / frames as f64;
            log::info!(
                "Display worker: {} frames, avg per frame: {:.2} ms idle, {:.2} ms copy, {:.2} ms set_crtc",
                frames,
                avg_ms(idle),
                avg_ms(copy),
                avg_ms(set_crtc)
            );
        }

        Self::restore_crtc(&card, &config, saved_crtc.as_ref());
        front.destroy(&card);
        back.destroy(&card);

        log::info!("Display worker thread terminated");
    }

    /// Puts the display back as it was before the thread started, or switches it off
    /// when it showed nothing. The scan-out buffers must not be destroyed while the
    /// display still points at them.
    fn restore_crtc(card: &Card, config: &DisplayThreadConfig, saved: Option<&crtc::Info>) {
        let result = match saved {
            Some(info) if info.mode().is_some() && info.framebuffer().is_some() => card.set_crtc(
                config.crtc,
                info.framebuffer(),
                info.position(),
                &[config.connector],
                info.mode(),
            ),
            _ => card.set_crtc(config.crtc, None, (0, 0), &[], None),
        };

        if let Err(e) = result {
            log::warn!("Failed to restore the display state: {}", e);
        }
    }

    /// Converts `command` to XRGB8888 and writes it into `dumb_buffer`.
    ///
    /// `row` is a scratch buffer of `width * 4` bytes.
    fn copy_to_dumb_buffer(
        card: &Card,
        dumb_buffer: &mut DumbBuffer,
        command: &DisplayCommand,
        row: &mut [u8],
    ) -> Result<(), String> {
        // The hardware row pitch may be larger than `width * 4`.
        let pitch = dumb_buffer.pitch() as usize;
        let mut mapping = card
            .map_dumb_buffer(dumb_buffer)
            .map_err(|e| format!("Failed to map dumb buffer: {}", e))?;

        let layout = *command.readback.layout();
        command.readback.with_data(|pixels| {
            write_frame(
                pixels,
                layout.padded_bytes_per_row,
                layout.bgra,
                layout.width as usize,
                layout.height as usize,
                mapping.as_mut(),
                pitch,
                row,
            )
        })
    }
}

/// Writes the raw readback rows `src` (4 bytes per pixel, rows `src_stride` bytes apart)
/// into `dst` as XRGB8888, whose rows start `pitch` bytes apart. Padding bytes at the end
/// of a destination row are left untouched. `row` is a scratch buffer of `width * 4`
/// bytes.
///
/// Each row is first copied into the cached scratch row `row` in one go: `src` is mapped
/// GPU memory, uncached on a Raspberry Pi 4, where reading it pixel by pixel is orders of
/// magnitude slower than a `memcpy`. XRGB8888 is B, G, R, X in memory, the same as a BGRA
/// readback, so those rows are written unchanged (the X byte is ignored by the display).
/// RGBA rows swap R and B.
fn write_frame(
    src: &[u8],
    src_stride: usize,
    bgra: bool,
    width: usize,
    height: usize,
    dst: &mut [u8],
    pitch: usize,
    row: &mut [u8],
) -> Result<(), String> {
    let row_bytes = width * 4;

    if src_stride < row_bytes {
        return Err(format!(
            "Source row stride {} is smaller than a row of {} bytes",
            src_stride, row_bytes
        ));
    }
    if src.len() < src_stride * height {
        return Err(format!(
            "Pixel data size mismatch: expected at least {}, got {}",
            src_stride * height,
            src.len()
        ));
    }
    if row.len() != row_bytes {
        return Err(format!(
            "Frame width {} does not match the display width",
            width
        ));
    }
    if pitch < row_bytes {
        return Err(format!(
            "Row pitch {} is smaller than a row of {} bytes",
            pitch, row_bytes
        ));
    }
    if dst.len() < pitch * height {
        return Err(format!(
            "Dumb buffer too small: {} bytes for {} rows of pitch {}",
            dst.len(),
            height,
            pitch
        ));
    }

    for y in 0..height {
        let src_row = &src[y * src_stride..y * src_stride + row_bytes];
        let dst_row = &mut dst[y * pitch..y * pitch + row_bytes];
        row.copy_from_slice(src_row);
        if !bgra {
            rgba_to_xrgb_in_place(row);
        }
        dst_row.copy_from_slice(row);
    }

    Ok(())
}

/// A dumb buffer together with the framebuffer that scans it out.
struct ScanoutBuffer {
    dumb_buffer: DumbBuffer,
    framebuffer: framebuffer::Handle,
}

impl ScanoutBuffer {
    fn create(card: &Card, width: u32, height: u32) -> Result<Self, DrmError> {
        use drm::buffer::DrmFourcc;

        let dumb_buffer = card
            .create_dumb_buffer((width, height), DrmFourcc::Xrgb8888, 32)
            .map_err(|e| DrmError::Init(format!("Failed to create dumb buffer: {}", e)))?;

        match card.add_framebuffer(&dumb_buffer, 24, 32) {
            Ok(framebuffer) => Ok(ScanoutBuffer {
                dumb_buffer,
                framebuffer,
            }),
            Err(e) => {
                if let Err(e) = card.destroy_dumb_buffer(dumb_buffer) {
                    log::warn!("Failed to destroy dumb buffer: {}", e);
                }
                Err(DrmError::Init(format!(
                    "Failed to create framebuffer: {}",
                    e
                )))
            }
        }
    }

    fn destroy(self, card: &Card) {
        if let Err(e) = card.destroy_framebuffer(self.framebuffer) {
            log::warn!("Failed to destroy framebuffer: {}", e);
        }
        if let Err(e) = card.destroy_dumb_buffer(self.dumb_buffer) {
            log::warn!("Failed to destroy dumb buffer: {}", e);
        }
    }
}

/// Converts a row of RGBA pixels into XRGB8888 (little-endian memory order B, G, R, X).
fn rgba_to_xrgb_in_place(row: &mut [u8]) {
    let (pixels, _) = row.as_chunks_mut::<4>();
    for px in pixels {
        px.swap(0, 2);
        px[3] = 0xFF;
    }
}

impl Drop for DisplayThread {
    fn drop(&mut self) {
        // Dropping the sender closes the channel, which makes the worker leave its
        // receive loop; it must happen before `join`.
        self.sender.take();

        if let Some(handle) = self.thread_handle.take() {
            if let Err(e) = handle.join() {
                log::error!("Failed to join display thread: {:?}", e);
            }
        }

        log::info!("Display thread shut down");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_to_xrgb_in_place_reorders_channels() {
        let mut row = [1, 2, 3, 0, 10, 20, 30, 0];

        rgba_to_xrgb_in_place(&mut row);

        // B, G, R, X for each pixel.
        assert_eq!(row, [3, 2, 1, 0xFF, 30, 20, 10, 0xFF]);
    }

    #[test]
    fn rgba_to_xrgb_in_place_handles_empty_row() {
        rgba_to_xrgb_in_place(&mut []);
    }

    // Two pixels per row, two rows, 4 bytes per pixel (B, G, R, A for the BGRA tests).
    const PIXELS_2X2: [u8; 16] = [
        1, 2, 3, 9, 4, 5, 6, 9, //
        7, 8, 9, 9, 10, 11, 12, 9,
    ];

    #[test]
    fn write_frame_copies_bgra_rows_unchanged() {
        let mut dst = [0u8; 16];
        let mut row = [0u8; 8];

        write_frame(&PIXELS_2X2, 8, true, 2, 2, &mut dst, 8, &mut row).unwrap();

        assert_eq!(dst, PIXELS_2X2);
    }

    #[test]
    fn write_frame_swaps_red_and_blue_for_rgba() {
        let mut dst = [0u8; 16];
        let mut row = [0u8; 8];

        write_frame(&PIXELS_2X2, 8, false, 2, 2, &mut dst, 8, &mut row).unwrap();

        assert_eq!(
            dst,
            [3, 2, 1, 0xFF, 6, 5, 4, 0xFF, 9, 8, 7, 0xFF, 12, 11, 10, 0xFF]
        );
    }

    #[test]
    fn write_frame_skips_source_padding_and_keeps_destination_padding() {
        // Source rows start 12 bytes apart (4 padding bytes), destination rows 12 bytes
        // apart as well, with different padding contents.
        let src = [
            1, 2, 3, 9, 4, 5, 6, 9, 0xEE, 0xEE, 0xEE, 0xEE, //
            7, 8, 9, 9, 10, 11, 12, 9, 0xEE, 0xEE, 0xEE, 0xEE,
        ];
        let mut dst = [0xAAu8; 24];
        let mut row = [0u8; 8];

        write_frame(&src, 12, true, 2, 2, &mut dst, 12, &mut row).unwrap();

        assert_eq!(&dst[0..8], &PIXELS_2X2[0..8]);
        assert_eq!(&dst[8..12], [0xAA; 4]);
        assert_eq!(&dst[12..20], &PIXELS_2X2[8..16]);
        assert_eq!(&dst[20..24], [0xAA; 4]);
    }

    #[test]
    fn write_frame_rejects_a_source_missing_the_padding_of_the_last_row() {
        // 12 byte stride, but the last row ends right after its pixels.
        let src = [
            1, 2, 3, 9, 4, 5, 6, 9, 0xEE, 0xEE, 0xEE, 0xEE, //
            7, 8, 9, 9, 10, 11, 12, 9,
        ];
        let mut dst = [0u8; 16];
        let mut row = [0u8; 8];

        let err = write_frame(&src, 12, true, 2, 2, &mut dst, 8, &mut row).unwrap_err();

        // The readback buffer always holds `stride * height` bytes, a shorter one is a bug.
        assert!(err.contains("size mismatch"), "{}", err);
    }

    #[test]
    fn write_frame_rejects_a_pixel_data_size_mismatch() {
        let mut dst = [0u8; 16];
        let mut row = [0u8; 8];

        let err = write_frame(&PIXELS_2X2[..15], 8, true, 2, 2, &mut dst, 8, &mut row).unwrap_err();

        assert!(err.contains("size mismatch"), "{}", err);
        assert_eq!(dst, [0u8; 16], "nothing may be written on error");
    }

    #[test]
    fn write_frame_rejects_a_source_stride_smaller_than_a_row() {
        let mut dst = [0u8; 16];
        let mut row = [0u8; 8];

        let err = write_frame(&PIXELS_2X2, 4, true, 2, 2, &mut dst, 8, &mut row).unwrap_err();

        assert!(err.contains("stride"), "{}", err);
    }

    #[test]
    fn write_frame_rejects_a_scratch_row_of_the_wrong_width() {
        let mut dst = [0u8; 16];
        let mut row = [0u8; 4];

        let err = write_frame(&PIXELS_2X2, 8, true, 2, 2, &mut dst, 8, &mut row).unwrap_err();

        assert!(err.contains("width"), "{}", err);
    }

    #[test]
    fn write_frame_rejects_a_pitch_smaller_than_a_row() {
        let mut dst = [0u8; 16];
        let mut row = [0u8; 8];

        let err = write_frame(&PIXELS_2X2, 8, true, 2, 2, &mut dst, 4, &mut row).unwrap_err();

        assert!(err.contains("pitch"), "{}", err);
    }

    #[test]
    fn write_frame_rejects_a_destination_that_is_too_small() {
        let mut dst = [0u8; 15];
        let mut row = [0u8; 8];

        let err = write_frame(&PIXELS_2X2, 8, true, 2, 2, &mut dst, 8, &mut row).unwrap_err();

        assert!(err.contains("too small"), "{}", err);
    }
}
