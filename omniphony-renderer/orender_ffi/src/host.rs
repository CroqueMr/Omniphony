//! Pull APIs for hosts which own playback and have no OSC client.
use super::{Engine, OrenderRenderer};
use bridge_api::RChannelLabel;
use std::panic::{AssertUnwindSafe, catch_unwind};

fn label(code: u8) -> Option<RChannelLabel> {
    use RChannelLabel::*;
    const LABELS: &[RChannelLabel] = &[
        L, R, C, LFE, Ls, Rs, Tfl, Tfr, Tsl, Tsr, Tbl, Tbr, Lsc, Rsc, Lb, Rb, Cb, Tc, Lsd, Rsd, Lw,
        Rw, Tfc, LFE2,
    ];
    LABELS.get(usize::from(code)).copied()
}

/// Rate of the last rendered block in Hz. Before rendering, the configured rate.
/// Zero for an invalid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_render_rate(r: *const OrenderRenderer) -> u32 {
    if r.is_null() {
        return 0;
    }
    // SAFETY: the caller holds a live session.
    unsafe { &*r.cast::<Engine>() }.render_rate()
}

/// Render one block of interleaved host PCM, using the configured sample rate.
/// A channel is a distinct fixed OrenderChannelLabel in the range 0..23.
/// Reset between encoded and PCM streams. For the renderer's delayed output,
/// after the last drain call with both input pointers NULL and channels zero,
/// passing the delay as frames (in blocks of at most 16384 if needed). This is
/// independent of decoder drain. Do not feed delayed output after a seek.
/// Returns the number of frames written, -1 for invalid arguments, -2 for
/// render failure. Check capacity before calling: frames * output channels.
/// Safety: valid exclusive session, non-overlapping readable input/labels
/// and writable output buffers of the lengths given.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_render_pcm(
    r: *mut OrenderRenderer,
    pcm: *const f32,
    frames: u32,
    labels: *const u8,
    channels: u32,
    out: *mut f32,
    cap: usize,
) -> i32 {
    if r.is_null() || out.is_null() || !(1..=16384).contains(&frames) || channels > 24 {
        return -1;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: non-null handle with exclusive access from the caller.
        let engine = unsafe { &mut *r.cast::<Engine>() };
        let expected = frames as usize * engine.channel_count() as usize;
        if cap < expected {
            return -1;
        }
        let block = if channels == 0 && pcm.is_null() && labels.is_null() {
            engine.render_silence(frames)
        } else {
            if channels == 0 || labels.is_null() || pcm.is_null() {
                return -1;
            }
            let mut map = [RChannelLabel::Unknown; 24];
            // SAFETY: input and labels are non-null, caller owns both spans.
            let codes = unsafe { std::slice::from_raw_parts(labels, channels as usize) };
            for (index, &code) in codes.iter().enumerate() {
                let Some(ch) = label(code) else {
                    return -1;
                };
                if map[..index].contains(&ch) {
                    return -1;
                }
                map[index] = ch;
            }
            // SAFETY: input was checked non-null and both dimensions are bounded.
            let input = unsafe { std::slice::from_raw_parts(pcm, frames as usize * codes.len()) };
            if input.iter().any(|x| !x.is_finite()) {
                return -1;
            }
            engine.render_host_samples(input, &map[..codes.len()])
        };
        let Ok(Some(audio)) = block else { return -2 };
        if audio.samples.len() != expected || audio.n_frames != frames as usize {
            engine.recycle_block(audio);
            return -2;
        }
        // SAFETY: capacity was checked and samples reside in engine-owned memory.
        unsafe {
            std::ptr::copy_nonoverlapping(audio.samples.as_ptr(), out, expected);
        }
        engine.recycle_block(audio);
        frames as i32
    }))
    .unwrap_or(-2)
}

/// Latest dynamic object in native coordinates. Peak is the input's absolute
/// linear peak over the block, before the metadata gain in dB. A negative peak
/// indicates that no channel was mapped. Polar coordinates match the OSC API.
#[repr(C)]
pub struct OrenderObject {
    pub id: u32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub gain_db: f32,
    pub peak: f32,
    pub polar: u32,
    pub muted: u32,
}

/// Opt in by supplying a writable buffer for cap entries. Returns the number
/// written (at most cap). The first call subscribes from the next rendered
/// metadata payload. Pass NULL or zero capacity to stop collecting.
/// Call from the render thread between packets, never concurrently with decode.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_read_objects(
    r: *mut OrenderRenderer,
    out: *mut OrenderObject,
    cap: u32,
) -> u32 {
    if r.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller holds the session exclusively.
        let engine = unsafe { &mut *r.cast::<Engine>() };
        let enabled = !out.is_null() && cap > 0;
        engine.set_object_monitor(enabled);
        if !enabled {
            return 0;
        }
        let mut written = 0;
        engine.visit_objects(|id, object, peak| {
            if written < cap {
                // SAFETY: the caller supplies space for cap entries.
                unsafe {
                    out.add(written as usize).write(OrenderObject {
                        id,
                        x: object.x,
                        y: object.y,
                        z: object.z,
                        gain_db: object.gain,
                        peak,
                        polar: u32::from(object.coord_mode == "polar"),
                        muted: u32::from(object.still),
                    });
                }
                written += 1;
            }
        });
        written
    }))
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accept_only_named_fixed_channels() {
        for code in 0..=u8::MAX {
            assert_eq!(label(code).map(|c| c as u8), (code < 24).then_some(code));
        }
    }

    #[test]
    fn absent_host_is_inert() {
        let r = std::ptr::null_mut();
        // SAFETY: null arguments are accepted for validation.
        unsafe {
            assert_eq!(orender_read_objects(r, std::ptr::null_mut(), 12), 0);
            assert_eq!(orender_render_rate(r), 0);
            assert_eq!(
                orender_render_pcm(
                    r,
                    std::ptr::null(),
                    32,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    0
                ),
                -1
            );
        }
    }
}

/// Install a speaker correction bank once, before the first packet. Each
/// channel is in orender_channel_layout order. A zero length means unity.
/// Copies all taps. Return 0 on success. On failure discard this instance.
/// Safety: exclusive live handle, two readable arrays of count elements and
/// a readable array of lengths[i] finite f32 samples for each nonempty entry.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_prepare_filters(
    r: *mut OrenderRenderer,
    rate: u32,
    taps: *const *const f32,
    lengths: *const u32,
    count: u32,
) -> i32 {
    if r.is_null()
        || taps.is_null()
        || lengths.is_null()
        || !(1..=64).contains(&count)
        || !(8000..=192000).contains(&rate)
    {
        return -1;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: all array lengths are part of the call contract.
        let engine = unsafe { &mut *r.cast::<Engine>() };
        let ptrs = unsafe { std::slice::from_raw_parts(taps, count as usize) };
        let lengths = unsafe { std::slice::from_raw_parts(lengths, count as usize) };
        let mut bank: Vec<&[f32]> = Vec::with_capacity(count as usize);
        for (&ptr, &len) in ptrs.iter().zip(lengths) {
            if len == 0 {
                bank.push(&[]);
            } else if ptr.is_null() || len > rate * 4 {
                return -1;
            } else {
                // SAFETY: the corresponding nonempty entry is readable.
                bank.push(unsafe { std::slice::from_raw_parts(ptr, len as usize) });
            }
        }
        match engine.prepare_filters(rate, &bank) {
            Ok(()) => 0,
            Err(_) => -2,
        }
    }))
    .unwrap_or(-3)
}

/// Inspect a prepared external binaural stage after rendering its first block.
/// Set bit 0 for an HRIR load error, bit 1 for a selected but missing BRIR,
/// bit 2 for a resident BRIR. Negative for an invalid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_ear_status(r: *const OrenderRenderer) -> i32 {
    if r.is_null() {
        return -1;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller holds a live session.
        let control = unsafe { &*r.cast::<Engine>() }.renderer_control();
        let hrir = control.binaural_hrir_status();
        let brir = control.binaural_brir_status();
        i32::from(hrir.error.is_some())
            | (i32::from(brir.error.is_some() || (!brir.path.is_empty() && brir.loaded.is_none()))
                << 1)
            | (i32::from(brir.loaded.is_some()) << 2)
    }))
    .unwrap_or(-1)
}

/// Read the next diagnostic into a nul-terminated UTF-8 buffer, advancing
/// the caller's sequence. Start at zero. Returns 0 for no records, 1 for
/// errors, 2 for warnings, 3 for info, 4 otherwise. Call off the audio thread.
/// The cursor and buffer must be writable, disjoint, and live for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_read_log(
    cursor: *mut u64,
    buf: *mut std::ffi::c_char,
    capacity: usize,
) -> i32 {
    if cursor.is_null() || buf.is_null() || capacity < 2 {
        return -1;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: non-null, exclusively owned by the caller.
        let cursor = unsafe { &mut *cursor };
        let Some(record) = orender_engine::live_records_since(*cursor)
            .into_iter()
            .min_by_key(|r| r.seq)
        else {
            return 0;
        };
        let message = format!("{}: {}", record.target, record.message);
        let mut size = (capacity - 1).min(message.len());
        while !message.is_char_boundary(size) {
            size -= 1;
        }
        // SAFETY: the caller's independent buffer holds at least size + 1 bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(message.as_ptr(), buf.cast::<u8>(), size);
            buf.add(size).write(0);
        }
        *cursor = record.seq;
        match record.level.as_str() {
            "error" => 1,
            "warn" => 2,
            "info" => 3,
            _ => 4,
        }
    }))
    .unwrap_or(-1)
}

#[test]
fn log_cursor_never_writes_past_capacity() {
    let mut buf = [42; 9];
    let mut seq = 0;
    super::init_logging();
    log::error!("measurement 音 test");
    // SAFETY: the actual array is larger than the region offered.
    let result = unsafe { orender_read_log(&mut seq, buf.as_mut_ptr(), 8) };
    assert!(result > 0 && seq > 0 && buf[..8].contains(&0));
    assert_eq!(buf[8], 42);
    assert_eq!(
        unsafe { orender_read_log(&mut seq, buf.as_mut_ptr(), 1) },
        -1
    );
}

/// Opaque host measurement channel. Only one owner per dedicated renderer.
pub struct OrenderMeasure(orender_engine::osc::LocalMeasurement);

/// Create a local channel on a dedicated, network-disabled speaker renderer.
/// Close it before destroying that renderer. Never call on the audio thread.
/// The host must confirm the output, user consent and sweep level separately.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_measure_open(r: *const OrenderRenderer) -> *mut OrenderMeasure {
    if r.is_null() {
        return std::ptr::null_mut();
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller holds the session exclusively during setup.
        let control = unsafe { &*r.cast::<Engine>() }.renderer_control();
        Box::into_raw(Box::new(OrenderMeasure(
            orender_engine::osc::LocalMeasurement::new(control),
        )))
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// Poll the lease with a null request and zero length. Otherwise exchange one
/// JSON request, returning the number of response bytes or -1 on failure.
/// The host must provide a 65536-byte reply buffer before sending a command.
/// The request, reply and channel must not overlap. Calls are serialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_measure_exchange(
    channel: *mut OrenderMeasure,
    request: *const u8,
    len: usize,
    reply: *mut u8,
    capacity: usize,
) -> i32 {
    if channel.is_null() || len > 65536 {
        return -1;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: exclusively borrowed for this call.
        let service = unsafe { &mut *channel };
        if len == 0 && request.is_null() {
            service.0.poll();
            return 0;
        }
        if request.is_null() || reply.is_null() || capacity < 65536 {
            return -1;
        }
        // SAFETY: the host offers len bytes in a separate request buffer.
        let Some(bytes) = service
            .0
            .exchange(unsafe { std::slice::from_raw_parts(request, len) })
        else {
            return -1;
        };
        if bytes.len() > capacity {
            return -1;
        }
        // SAFETY: response length is bounded above by capacity.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), reply, bytes.len());
        }
        bytes.len() as i32
    }))
    .unwrap_or(-1)
}

/// Cancel active signals and release a channel exactly once. Null is accepted.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_measure_close(channel: *mut OrenderMeasure) {
    if !channel.is_null() {
        // SAFETY: ownership of the handle from measure_open is returned here.
        let _ = catch_unwind(AssertUnwindSafe(|| drop(unsafe { Box::from_raw(channel) })));
    }
}

pub struct OrenderTracking(orender_engine::head_tracker::LocalTracking);

/// Obtain a weak tracker control before handing the engine to playback.
/// Its query and recenter calls may run on a separate control thread.
/// Release with orender_tracking_close after the last control call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_tracking_open(r: *const OrenderRenderer) -> *mut OrenderTracking {
    if r.is_null() {
        return std::ptr::null_mut();
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the owner holds a live, idle renderer while creating the control.
        let control = unsafe { &*r.cast::<Engine>() }.renderer_control();
        Box::into_raw(Box::new(OrenderTracking(
            orender_engine::head_tracker::LocalTracking::new(&control),
        )))
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// Select the supplied tracker helper on a binaural stream (1 Nx, 2 Sony).
/// Returns 1 if accepted. This does not imply a pose has arrived.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_tracking_select(
    handle: *const OrenderTracking,
    source: u8,
) -> i32 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: the control is owned by the caller until close.
    catch_unwind(AssertUnwindSafe(|| {
        i32::from(unsafe { &*handle }.0.select(source))
    }))
    .unwrap_or(0)
}

/// Tracker state. 0 off, 1 awaiting a pose, 2 fresh, 3 stale. Negative if unavailable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_tracking_state(handle: *const OrenderTracking) -> i32 {
    if handle.is_null() {
        return -1;
    }
    // SAFETY: the control is owned by the caller until close.
    catch_unwind(AssertUnwindSafe(|| unsafe { &*handle }.0.state())).unwrap_or(-1)
}

/// Set forward for this stream only. 1 on success. Never uses a stale pose.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_tracking_recenter(handle: *const OrenderTracking) -> i32 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: the control is owned by the caller until close.
    catch_unwind(AssertUnwindSafe(|| {
        i32::from(unsafe { &*handle }.0.recenter())
    }))
    .unwrap_or(0)
}

/// Release a tracker control, once. Null is a no-op.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn orender_tracking_close(handle: *mut OrenderTracking) {
    if !handle.is_null() {
        // SAFETY: the caller returns the allocation from orender_tracking_open.
        drop(unsafe { Box::from_raw(handle) });
    }
}
