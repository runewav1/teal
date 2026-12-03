//! Typography for the application shell.

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UiConfig {
    /// `None` uses the platform UI family.
    pub font_family: Option<String>,
    /// Logical pixels. `None` uses the platform UI size.
    pub font_size: Option<f32>,
}

#[test]
fn typography_round_trips_independently_of_terminal_font() {
    use super::{Config, formatter};

    let mut config = Config::default();
    config.load_str(
        "font-size = 20\nui:font-family = Segoe UI\nui:font-size = 15.5\n",
        None,
    );
    assert!(config.diagnostics().is_empty());
    assert_eq!(config.font.size, 20.0);
    assert_eq!(config.ui.font_family.as_deref(), Some("Segoe UI"));
    assert_eq!(config.ui.font_size, Some(15.5));
    let mut round_trip = Config::default();
    round_trip.load_str(&formatter::format(&config), None);
    assert_eq!(round_trip.ui, config.ui);
    config.load_str("ui:font-family = system\nui:font-size = system\n", None);
    assert_eq!(config.ui, UiConfig::default());
}
