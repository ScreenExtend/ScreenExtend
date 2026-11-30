/* Hand-written for the static build in build.rs (upstream generates it with CMake). Only the
 * best sinc converter is compiled; ScreenExtend uses nothing else. */
#define PACKAGE "libsamplerate"
#define VERSION "0.2.2"
#define CPU_CLIPS_NEGATIVE 0
#define CPU_CLIPS_POSITIVE 0
#define HAVE_STDBOOL_H 1
#define ENABLE_SINC_BEST_CONVERTER 1
