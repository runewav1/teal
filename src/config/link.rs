//! Link configuration.
//!
//! This ports `Config.LinkPreviews` from Ghostty's `src/config/Config.zig`.
//! The `link` key itself is accepted but not interpreted: upstream's
//! `RepeatableLink.parseCLI` returns `NotImplemented` too.
//!
//! # Divergence from Ghostty
//!
//! - Regex links are not stored or compiled. `link` entries produce a
//!   `not implemented` diagnostic, matching upstream's current behavior.
//! - URL matching and OSC 8 handling are runtime features of the terminal and
//!   app layers.

use super::value::config_enum;

config_enum! {
    /// When link previews are shown.
    ///
    /// Mirrors `Config.LinkPreviews`.
    pub enum LinkPreviews {
        /// Never show previews.
        False = "false",
        /// Always show previews.
        #[default]
        True = "true",
        /// Only show previews for OSC 8 hyperlinks.
        Osc8 = "osc8",
    }
}
