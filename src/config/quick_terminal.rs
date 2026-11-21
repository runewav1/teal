//! Quick terminal configuration.
//!
//! This ports the `quick-terminal-*`, `gtk-quick-terminal-*`, and
//! `resize-overlay`-adjacent fields of Ghostty's `src/config/Config.zig`
//! (`Config.QuickTerminalSize` and its enums).
//!
//! # Divergence from Ghostty
//!
//! - Size parsing reports every failure as [`ValueError::InvalidValue`] except
//!   for a missing value. Upstream distinguishes `MissingUnit` and
//!   `TooManyArguments`; both are recoverable config errors here.
//! - No windowing behavior is implemented.

use super::value::{ValueError, config_enum};

config_enum! {
    /// Where the quick terminal appears.
    ///
    /// Mirrors `Config.QuickTerminalPosition`.
    pub enum QuickTerminalPosition {
        /// Top of the screen.
        #[default]
        Top = "top",
        /// Bottom of the screen.
        Bottom = "bottom",
        /// Left side of the screen.
        Left = "left",
        /// Right side of the screen.
        Right = "right",
        /// Center of the screen.
        Center = "center",
    }
}

config_enum! {
    /// The layer the quick terminal is placed in.
    ///
    /// Mirrors `Config.QuickTerminalLayer`.
    pub enum QuickTerminalLayer {
        /// Above all windows.
        Overlay = "overlay",
        /// Top layer.
        #[default]
        Top = "top",
        /// Bottom layer.
        Bottom = "bottom",
        /// Background layer.
        Background = "background",
    }
}

config_enum! {
    /// The screen the quick terminal appears on.
    ///
    /// Mirrors `Config.QuickTerminalScreen`.
    pub enum QuickTerminalScreen {
        /// The main screen.
        #[default]
        Main = "main",
        /// The screen containing the mouse.
        Mouse = "mouse",
        /// The macOS menu bar screen.
        MacosMenuBar = "macos-menu-bar",
    }
}

config_enum! {
    /// How the quick terminal follows macOS spaces.
    ///
    /// Mirrors `Config.QuickTerminalSpaceBehavior`.
    pub enum QuickTerminalSpaceBehavior {
        /// Stay in the original space.
        Remain = "remain",
        /// Move to the active space.
        #[default]
        Move = "move",
    }
}

config_enum! {
    /// When the quick terminal receives keyboard input.
    ///
    /// Mirrors `Config.QuickTerminalKeyboardInteractivity`.
    pub enum QuickTerminalKeyboardInteractivity {
        /// Never receive keyboard input.
        None = "none",
        /// Receive input when focused.
        #[default]
        OnDemand = "on-demand",
        /// Always receive input.
        Exclusive = "exclusive",
    }
}

/// One axis size for the quick terminal.
///
/// Mirrors `Config.QuickTerminalSize.Size`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QuickTerminalSizeValue {
    /// A percentage of the parent dimension.
    Percentage(f32),
    /// An absolute pixel size.
    Pixels(u32),
}

impl QuickTerminalSizeValue {
    /// Parse `N%` or `Npx`.
    pub fn parse(input: &str) -> Result<Self, ValueError> {
        if input.is_empty() {
            return Err(ValueError::ValueRequired);
        }

        if let Some(value) = input.strip_suffix("px") {
            return super::value::parse_u32(value).map(Self::Pixels);
        }

        if let Some(value) = input.strip_suffix('%') {
            let percentage = super::value::parse_f32(value)?;
            if percentage < 0.0 {
                return Err(ValueError::InvalidValue);
            }
            return Ok(Self::Percentage(percentage));
        }

        // A bare value has no unit.
        Err(ValueError::InvalidValue)
    }

    /// Convert to pixels for a parent dimension.
    pub fn to_pixels(self, parent: u32) -> u32 {
        match self {
            Self::Percentage(value) => (value / 100.0 * parent as f32) as u32,
            Self::Pixels(value) => value,
        }
    }
}

impl std::fmt::Display for QuickTerminalSizeValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Percentage(value) => write!(f, "{value}%"),
            Self::Pixels(value) => write!(f, "{value}px"),
        }
    }
}

/// Pixel dimensions passed to [`QuickTerminalSize::calculate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dimensions {
    /// Parent width.
    pub width: u32,
    /// Parent height.
    pub height: u32,
}

/// The configured quick terminal size.
///
/// Mirrors `Config.QuickTerminalSize`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct QuickTerminalSize {
    /// Size along the position's primary axis.
    pub primary: Option<QuickTerminalSizeValue>,
    /// Size along the secondary axis.
    pub secondary: Option<QuickTerminalSizeValue>,
}

impl QuickTerminalSize {
    /// Parse `PRIMARY[,SECONDARY]`.
    pub fn parse(&mut self, input: &str) -> Result<(), ValueError> {
        let mut parts = input.split(',');

        let primary = parts
            .next()
            .map(|value| value.trim_matches([' ', '\t']))
            .ok_or(ValueError::ValueRequired)?;
        self.primary = Some(QuickTerminalSizeValue::parse(primary)?);

        self.secondary = match parts.next() {
            Some(value) => Some(QuickTerminalSizeValue::parse(
                value.trim_matches([' ', '\t']),
            )?),
            None => None,
        };

        if parts.next().is_some() {
            return Err(ValueError::InvalidValue);
        }

        Ok(())
    }

    /// Calculate the quick terminal dimensions for a position and parent.
    pub fn calculate(self, position: QuickTerminalPosition, dims: Dimensions) -> Dimensions {
        match position {
            QuickTerminalPosition::Left | QuickTerminalPosition::Right => Dimensions {
                width: self
                    .primary
                    .map_or(400, |value| value.to_pixels(dims.width)),
                height: self
                    .secondary
                    .map_or(dims.height, |value| value.to_pixels(dims.height)),
            },
            QuickTerminalPosition::Top | QuickTerminalPosition::Bottom => Dimensions {
                width: self
                    .secondary
                    .map_or(dims.width, |value| value.to_pixels(dims.width)),
                height: self
                    .primary
                    .map_or(400, |value| value.to_pixels(dims.height)),
            },
            QuickTerminalPosition::Center => {
                if dims.width >= dims.height {
                    Dimensions {
                        width: self
                            .primary
                            .map_or(800, |value| value.to_pixels(dims.width)),
                        height: self
                            .secondary
                            .map_or(400, |value| value.to_pixels(dims.height)),
                    }
                } else {
                    Dimensions {
                        width: self
                            .secondary
                            .map_or(400, |value| value.to_pixels(dims.width)),
                        height: self
                            .primary
                            .map_or(800, |value| value.to_pixels(dims.height)),
                    }
                }
            }
        }
    }
}

/// Quick terminal options.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickTerminalConfig {
    /// `quick-terminal-position`.
    pub position: QuickTerminalPosition,
    /// `quick-terminal-size`.
    pub size: QuickTerminalSize,
    /// `gtk-quick-terminal-layer`.
    pub gtk_layer: QuickTerminalLayer,
    /// `gtk-quick-terminal-namespace`.
    pub gtk_namespace: String,
    /// `quick-terminal-screen`.
    pub screen: QuickTerminalScreen,
    /// `quick-terminal-animation-duration`, in seconds.
    pub animation_duration: f64,
    /// `quick-terminal-autohide`.
    pub autohide: bool,
    /// `quick-terminal-space-behavior`.
    pub space_behavior: QuickTerminalSpaceBehavior,
    /// `quick-terminal-keyboard-interactivity`.
    pub keyboard_interactivity: QuickTerminalKeyboardInteractivity,
}

impl Default for QuickTerminalConfig {
    fn default() -> Self {
        Self {
            position: QuickTerminalPosition::Top,
            size: QuickTerminalSize::default(),
            gtk_layer: QuickTerminalLayer::Top,
            gtk_namespace: "ghostty-quick-terminal".to_owned(),
            screen: QuickTerminalScreen::Main,
            animation_duration: 0.2,
            autohide: cfg!(target_os = "macos"),
            space_behavior: QuickTerminalSpaceBehavior::Move,
            keyboard_interactivity: QuickTerminalKeyboardInteractivity::OnDemand,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors `Config.QuickTerminalSize` "parse QuickTerminalSize".
    #[test]
    fn parses_quick_terminal_size() {
        let mut value = QuickTerminalSize::default();

        value.parse("50%").unwrap();
        assert_eq!(
            value.primary,
            Some(QuickTerminalSizeValue::Percentage(50.0))
        );
        assert_eq!(value.secondary, None);

        value.parse("200px").unwrap();
        assert_eq!(value.primary, Some(QuickTerminalSizeValue::Pixels(200)));
        assert_eq!(value.secondary, None);

        value.parse("50%,200px").unwrap();
        assert_eq!(
            value.primary,
            Some(QuickTerminalSizeValue::Percentage(50.0))
        );
        assert_eq!(value.secondary, Some(QuickTerminalSizeValue::Pixels(200)));

        assert_eq!(value.parse(""), Err(ValueError::ValueRequired));
        assert_eq!(value.parse("69px,"), Err(ValueError::ValueRequired));
        assert_eq!(value.parse("69px,42%,69px"), Err(ValueError::InvalidValue));
        assert_eq!(value.parse("420"), Err(ValueError::InvalidValue));
        assert_eq!(value.parse("bobr"), Err(ValueError::InvalidValue));
        assert_eq!(value.parse("bobr%"), Err(ValueError::InvalidValue));
        assert_eq!(value.parse("-32%"), Err(ValueError::InvalidValue));
        assert_eq!(value.parse("-69px"), Err(ValueError::InvalidValue));
    }

    // Mirrors "calculate QuickTerminalSize".
    #[test]
    fn calculates_quick_terminal_size() {
        let landscape = Dimensions {
            width: 2560,
            height: 1600,
        };
        let portrait = Dimensions {
            width: 1600,
            height: 2560,
        };

        {
            let size = QuickTerminalSize::default();
            assert_eq!(
                size.calculate(QuickTerminalPosition::Top, landscape),
                Dimensions {
                    width: 2560,
                    height: 400
                }
            );
            assert_eq!(
                size.calculate(QuickTerminalPosition::Left, landscape),
                Dimensions {
                    width: 400,
                    height: 1600
                }
            );
            assert_eq!(
                size.calculate(QuickTerminalPosition::Center, landscape),
                Dimensions {
                    width: 800,
                    height: 400
                }
            );
            assert_eq!(
                size.calculate(QuickTerminalPosition::Center, portrait),
                Dimensions {
                    width: 400,
                    height: 800
                }
            );
        }

        {
            let size = QuickTerminalSize {
                primary: Some(QuickTerminalSizeValue::Percentage(20.0)),
                secondary: None,
            };
            assert_eq!(
                size.calculate(QuickTerminalPosition::Top, landscape),
                Dimensions {
                    width: 2560,
                    height: 320
                }
            );
            assert_eq!(
                size.calculate(QuickTerminalPosition::Left, landscape),
                Dimensions {
                    width: 512,
                    height: 1600
                }
            );
            assert_eq!(
                size.calculate(QuickTerminalPosition::Center, landscape),
                Dimensions {
                    width: 512,
                    height: 400
                }
            );
            assert_eq!(
                size.calculate(QuickTerminalPosition::Center, portrait),
                Dimensions {
                    width: 400,
                    height: 512
                }
            );
        }

        {
            let size = QuickTerminalSize {
                primary: Some(QuickTerminalSizeValue::Pixels(600)),
                secondary: None,
            };
            assert_eq!(
                size.calculate(QuickTerminalPosition::Top, landscape),
                Dimensions {
                    width: 2560,
                    height: 600
                }
            );
            assert_eq!(
                size.calculate(QuickTerminalPosition::Left, landscape),
                Dimensions {
                    width: 600,
                    height: 1600
                }
            );
            assert_eq!(
                size.calculate(QuickTerminalPosition::Center, landscape),
                Dimensions {
                    width: 600,
                    height: 400
                }
            );
            assert_eq!(
                size.calculate(QuickTerminalPosition::Center, portrait),
                Dimensions {
                    width: 400,
                    height: 600
                }
            );
        }

        {
            let size = QuickTerminalSize {
                primary: Some(QuickTerminalSizeValue::Percentage(69.0)),
                secondary: Some(QuickTerminalSizeValue::Pixels(420)),
            };
            assert_eq!(
                size.calculate(QuickTerminalPosition::Top, landscape),
                Dimensions {
                    width: 420,
                    height: 1104
                }
            );
            assert_eq!(
                size.calculate(QuickTerminalPosition::Left, landscape),
                Dimensions {
                    width: 1766,
                    height: 420
                }
            );
            assert_eq!(
                size.calculate(QuickTerminalPosition::Center, landscape),
                Dimensions {
                    width: 1766,
                    height: 420
                }
            );
            assert_eq!(
                size.calculate(QuickTerminalPosition::Center, portrait),
                Dimensions {
                    width: 420,
                    height: 1766
                }
            );
        }
    }
}
