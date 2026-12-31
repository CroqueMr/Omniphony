# Embedded gain (ABI 0.18)

Serialize both calls with processing on the thread that owns the renderer.
`orender_set_gain` accepts a master in dB (-24 through +12), a master-update
flag, a reduction flag (both 0 or 1) and a post-clip target (-12 through 0 dBFS).
A busy result is retryable. Only set the master-update flag when the listener
changes the master or explicitly restores it. A threshold edit leaves a held
reduction intact. Automatic gain reacts to a clipped block and cannot prevent
the first overload. The host owns explicit persistence of requested values.

`orender_read_gain` reports the effective master separately from the DialNorm
correction. The block count is cumulative for this renderer, including when
automatic gain is off. The last channel indexes the renderer layout. Reading
the snapshot leaves the OSC clip latch intact. Host downmix, volume, sink
processing and true peak are outside this meter.
