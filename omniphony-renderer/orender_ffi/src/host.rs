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
