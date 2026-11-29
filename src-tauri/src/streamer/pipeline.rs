#[cfg(target_os = "windows")]
#[allow(unused_imports)]
pub use crate::windows_utils::streamer::pipeline::{
    probe_bitrate, probe_live, start, start_on_monitor, EncodedFrame, Pipeline, SessionCapture,
};

#[cfg(target_os = "windows")]
pub use crate::windows_utils::streamer::pipeline::{
    start_on_display_deferred, start_on_display_while,
};

#[cfg(target_os = "windows")]
#[allow(unused_imports)]
pub use crate::windows_utils::streamer::capture::{
    monitor_device_names, monitor_dimensions, monitor_dimensions_owned, monitor_rect,
    set_display_mode, set_display_mode_owned, set_display_orientation, set_display_resolution,
    set_display_scale, set_display_scale_owned,
};

#[cfg(target_os = "windows")]
#[allow(unused_imports)]
pub use crate::windows_utils::virtual_display::{
    attached_display_paths, claim_display_identity, forget_display_identity,
};

#[cfg(target_os = "windows")]
#[allow(unused_imports)]
pub use crate::windows_utils::{
    apply_display_topology_extend, force_display_topology_extend, force_extend_by_saved_topology,
    saved_topology_extend_due, set_display_topology_extend,
};

#[cfg(target_os = "macos")]
#[allow(unused_imports)]
pub use crate::macos_utils::streamer::pipeline::{
    probe_bitrate, probe_live, start, start_on_monitor, EncodedFrame, Pipeline, SessionCapture,
};

#[cfg(target_os = "macos")]
#[allow(unused_imports)]
pub use crate::macos_utils::streamer::pipeline::{
    apply_display_topology_extend, attached_display_paths, claim_display_identity,
    force_display_topology_extend, force_extend_by_saved_topology, forget_display_identity,
    monitor_device_names, monitor_dimensions, monitor_dimensions_owned, monitor_rect,
    saved_topology_extend_due, set_display_mode, set_display_mode_owned, set_display_orientation,
    set_display_resolution, set_display_scale, set_display_scale_owned,
    set_display_topology_extend,
};

/// What one attempt of the attach poll's extend fallback did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtendAttempt {
    /// Every display of ours already has a desktop of its own (or none is connected yet).
    NotNeeded,
    /// Windows took the extend topology.
    Applied,
    /// Windows refused it; the next attempt may do better.
    Refused,
    /// It changed the resolution of one of the user's displays: no further attempt.
    ChangedTheirs,
}
