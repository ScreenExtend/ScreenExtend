# libsamplerate 0.2.2

The best-quality sinc converter (`SRC_SINC_BEST_QUALITY`) from libsamplerate, built statically by
`build.rs` and used by `src/streamer/audio/resample.rs` to bring captured system audio to 48 kHz.

- Source: https://github.com/libsndfile/libsamplerate, tag `0.2.2` (commit `c96f5e3`).
- License: BSD-2-Clause, see `COPYING`.
- Files are upstream byte for byte. `config.h` is ours (upstream generates it with CMake) and
  enables only the best converter, so `fastest_coeffs.h`, `mid_qual_coeffs.h`, the tests and the
  build system are left out.
