//! The link governor and the budgeted resends, shared by the Windows and macOS hosts. The
//! encode-thread hooks live in each platform's pipeline; this is everything else.

pub mod governor;
pub mod rtx;

/// Each host's own A/B switches, under the names the Windows host has always used.
pub(crate) mod tune {
    /// Behaviour that ships on.
    #[cfg(windows)]
    pub(crate) fn on(name: &'static str) -> bool {
        crate::windows_utils::streamer::tune::on(name)
    }

    /// A candidate that ships off.
    #[cfg(windows)]
    pub(crate) fn candidate(name: &'static str) -> bool {
        crate::windows_utils::streamer::tune::candidate(name)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn on(name: &'static str) -> bool {
        crate::macos_utils::streamer::tune::enabled(name)
            && !(name == "link_governor" && crate::streamer::config::link_governor_disabled())
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn candidate(name: &'static str) -> bool {
        crate::macos_utils::streamer::tune::enabled(name)
    }
}
