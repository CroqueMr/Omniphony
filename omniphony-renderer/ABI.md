# liborender C ABI contract

`orender_ffi` builds the engine's only stable C surface: `liborender.so.<major>`
(Linux) / `orender.dll` (Windows) / `liborender.dylib` (macOS), described by the
generated header `orender_ffi/include/orender.h`. Known consumers: mpv's
`ad_orender.c` decoder + `orender_overlay.c` overlay client, and the smoke test
`orender_ffi/examples/smoke.c`. The `orender` CLI does NOT use this ABI — it
links the engine as a Rust crate.

## Version numbers (who is who)

| Number | Where | Meaning |
|---|---|---|
| ABI major (`ORENDER_ABI_MAJOR`) | `orender_ffi/src/lib.rs`, `#define` in header, `orender_version_major()` | Breaking-change counter. Linux soname `liborender.so.<major>` derives from it (build.rs). |
| ABI minor (`ORENDER_ABI_MINOR`) | same | Additive-change counter. Logging/diagnostics only. |
| Crate version (the release version, `[workspace.package]`) | crate, `orender_build_id()`, the `vX.Y.Z` release and its `liborender-vX.Y.Z-<platform>.zip` assets, Arch `pkgver` | Package/release identity, shared with Studio and `orender` (#676). Moves faster than the ABI pair. |
| Build fingerprint | `orender_build_id()`, `/omniphony/state/render/version` | git-describe + build time; identifies the exact build. |

The ABI pair and the crate version have different lifecycles on purpose: a
release with no header change bumps the crate version only. Until 0.6.0 the
library had its own `liborender-v*` releases; it now ships as assets of every
`v*` release, and the README's compatibility table (and the release's
`omniphony-<tag>-manifest.json`) names the ABI pair each release carries.

## Change policy

- **Additive** (new exported function, new `orender_set_option` key, enum value
  **appended**): bump `ORENDER_ABI_MINOR`. Existing consumers keep working
  unchanged.
- **Breaking** (changing/removing a symbol or its semantics, touching a struct
  layout, reordering/removing enum values): bump `ORENDER_ABI_MAJOR`, reset
  minor to 0. The Linux soname follows automatically; Windows/macOS file names
  do not change — consumers there are protected only by the runtime check.

**`OrenderConfig` is frozen at ABI major 0.** It crosses the boundary by layout
with no size handshake. New knobs go through `orender_set_option` (post-create)
or the config YAML (create-time), never through new struct fields.

**`OrenderChannelLabel` is append-only** and must mirror
`bridge_api::RChannelLabel` exactly — a unit test in `orender_ffi` asserts
discriminant parity and breaks the build when `bridge_api` adds a variant.

## Consumer contract

At load time a consumer must:

1. Resolve `orender_version_major`/`orender_version_minor` first; reject the
   library if they are missing (pre-handshake build).
2. Reject the library if `orender_version_major() != ORENDER_ABI_MAJOR` it was
   compiled against.
3. Gate optional features on **symbol presence** (`dlsym`), not on the minor.
   The minor is for logs. This makes both skew directions degrade gracefully:
   an older library just lacks the newer optional symbols; a newer library
   keeps every old symbol working.
4. Log `orender_build_id()` (when present) and the path the library was loaded
   from.

Probing an `orender_set_option` key: a return of `-1` means "this build does
not know that key" — treat it as feature-unavailable, not as an error.

## Options

`orender_set_option` keys, in the order they were added:

| Key | Values | Since | Meaning |
|---|---|---|---|
| `decode_thread` | `on`, `off` (default), `live` (0.11) | 0.10 | Decode on a thread of its own, overlapping the render, so the two share the work across two cores. A packet's audio then comes back from a later `orender_process` call — one packet's per call, about 30 ms of audio behind, or one packet if that is longer; occasionally two while the queue shrinks, so size the buffer for two — or from `orender_drain`, so only a host that takes its timestamps from what the call returns (see [Output timestamps](#output-timestamps)) and drains at end of stream should turn it on. `on`/`off` force it: switch them while nothing is in flight — right after `orender_create`, after `orender_reset`, or once `orender_drain` has returned 0 frames; turning it off with packets still on the thread returns -2. `live` hands the choice to the user's `render.decode_thread` option (config.yaml, Studio, OSC); the engine follows it at packet boundaries, and when it is turned off mid-stream the thread winds down a packet per call before decoding goes back inline. |
| `heard_us` | a decimal integer | 0.12 | Where the listener is, in the microseconds `*out_pts_us` counts (see [Output timestamps](#output-timestamps)), so from 0 after `orender_reset`. A host that buffers what it is handed plays it later than it is rendered — Kodi banks seconds of it — and only the host knows how much. Reported as the audio plays (a few dozen times a second is plenty), it reaches OSC clients as `/omniphony/playout/heard`, together with `/omniphony/playout/block` markers naming the block each stream message describes, so a client such as Studio can show each block when it is heard. The engine holds nothing back; a host that never sets it changes nothing. |

## Output timestamps

A call's audio can be placed two ways, both right whether `decode_thread` is on
or off. Neither is the packet just passed in once the thread is on: its audio
comes back later.

- `*out_pts_us` (`orender_process`, `orender_drain`): where that audio sits in
  the stream, from the samples decoded since `orender_create` or the last
  `orender_reset`, so it starts again from 0 after a reset. For a host that
  keeps its own clock from the start of playback.
- `orender_output_packet_pts` (0.11): the `pts_us` the host passed to
  `orender_process` with the packet that audio was decoded from (the first
  one's, when a call returns two), or return 0 when the call returned none.
  For a host that stamps its output with its demuxer timestamps, as mpv does.
  `orender_process` carries `pts_us` through untouched (read since 0.11), so a
  host with no timestamp for a packet passes a value of its choosing and gets
  it back; mpv uses `INT64_MIN`.

## End of stream

`orender_drain` renders what the engine still holds when the input ends: with
`decode_thread` on, the packets still on the thread. One packet's audio per
call, as `orender_process` returns it, so a buffer that fits one packet's audio
fits a drain too: call it until it returns 0 frames. It is not a reset, and not
a DSP/reverb-tail flush; call `orender_reset` on a seek. A short output buffer
returns 1 with zero frames and keeps the audio: call drain again with a larger
buffer before sending more input — `orender_process` refuses input until it has
been collected. `orender_reset` discards it.

A packet the decoder fails on does not end the drain: it is logged and skipped,
and the call returns the audio that follows it.

A drain tells the decoder nothing: a host may drain between two packets. A
decoder bridge that holds audio back until it knows what follows
([BRIDGE_API.md](BRIDGE_API.md#end-of-raw-input)) learns from an empty packet
that nothing does; without one, that audio is lost. A host that feeds raw
packets gets everything with:

1. `orender_drain` until it returns 0 frames;
2. one `orender_process` with `pkt_len` 0 (`pkt` must still not be NULL), and
   play what it returns;
3. `orender_drain` again until it returns 0 frames;
4. from 2 again, unless neither 2 nor 3 returned a frame.

The drain in 3 matters with `decode_thread` on: the empty packet is decoded on
the thread too, so the call in 2 usually returns 0 frames and its audio comes
from the drain.

## Bump checklist

1. Edit `ORENDER_ABI_MINOR` (or `MAJOR`) in `orender_ffi/src/lib.rs` and extend
   the changelog comment above it.
2. `cargo build -p orender_ffi` — regenerates `include/orender.h`; commit it.
3. If breaking: expect the soname to change; update packaging (`PKGBUILD`
   symlinks) and warn mpv-omniphony (bundled lib name changes).
4. `cargo test -p orender_ffi` + run `examples/smoke.c` (CI does both).

## Local host input and monitoring (ABI 0.13)

Probe for each symbol before use. The session, buffers and monitor subscription
belong to one render thread. A host that requests neither feature retains
the existing packet path and need not start a control server.

* orender_render_rate returns the stream rate used by the renderer.
* orender_render_pcm accepts interleaved floats and an explicit fixed layout.
  It delegates to the same PCM rendering path as the standalone renderer.
  A reset separates host PCM and compressed input. Unknown or duplicate
  channels, non-finite samples and undersized output are rejected.
* To compensate fixed DSP delay in a finite file, discard that many samples
  at the beginning, complete the usual packet and decoder drains, then call
  orender_render_pcm with both inputs null and zero channels for precisely
  that many frames. Drop output beyond the requested duration on short files.
  Never render this tail on a seek or also adjust the presentation time.
* orender_read_objects subscribes to the same object declarations and
  channel bindings as the OSC view. Poll on the session owner and publish
  a bounded copy to other threads. A negative peak means no measured input.
  It does not imply silence. Static channel beds are never scene objects.
  Unsubscribe by passing zero capacity. A reset invalidates previous poses.

The tests host::tests in orender_ffi exercise the input contract. End-to-end
consumers should include a stream shorter than the binaural latency, a
fixed bed and a genuine object presentation.

For raw E-AC-3 only, the optional align_joc key requests that a supporting
bridge remove the QMF reconstruction delay and return the displaced samples
at end of input. Enable this before the first packet. The default stays off.
Date the output from sample counts, without adding a separate JOC correction.
A first sub-frame no longer than the reconstruction delay retains native
timing. PCM, IEC and speaker/headphone processing delays are independent.

## Host speaker correction (ABI 0.14)

An optional host calls orender_prepare_filters once, after layout selection
and before input. Supply channels in orender_channel_layout order. An empty
channel uses the identity response. All nonempty FIRs are validated, resampled
and prepared synchronously. Discard the renderer if preparation fails. As with
all DSP, read the latency after the first processed block. Headphone output
cannot apply a speaker bank. The function does not open a device or a port.

## Embedded stage preparation and diagnostics (ABI 0.15)

Set `synchronous_stages` to `on` before feeding headphone input if the
host cannot change its presentation latency mid-stream. The default stays
asynchronous. Read `orender_ear_status` after processing and forward
diagnostics via `orender_read_log` from the host control thread. The log
is process-wide and bounded. Each consumer owns its sequence number.

## Local measurement channel (ABI 0.16)

Create a separate speaker renderer without network control. The caller owns
a single measurement channel on it. Send only discovery, begin, sweep,
status, stop and end requests as specified in the measurement protocol.
Drive PCM silence continuously and poll the lease from the control thread.
Discard pending device output on interruption. Complete a measurement
only after playout. Close the channel before destroying the renderer.
Network sessions remain separate and keep the original peer checks.
