//! Runtime diagnostics and opt-in debug logging.
//!
//! Warnings and errors are always written to stderr. Debug output is enabled
//! with `TEAL_DEBUG`. A bare truthy value enables the low-volume application
//! topics; verbose input, scrolling, statistics and GPU topics must be named
//! explicitly because they can emit output for every event or frame.

use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Topic {
    App,
    Api,
    Action,
    Config,
    Control,
    Renderer,
    Input,
    Scroll,
    Scrollback,
    Stats,
    Gpu,
}

impl Topic {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Api => "api",
            Self::Action => "action",
            Self::Config => "config",
            Self::Control => "control",
            Self::Renderer => "renderer",
            Self::Input => "input",
            Self::Scroll => "scroll",
            Self::Scrollback => "scrollback",
            Self::Stats => "stats",
            Self::Gpu => "gpu",
        }
    }

    const fn bit(self) -> u32 {
        1 << (self as u32)
    }

    fn parse(token: &str) -> Option<Self> {
        match token {
            "app" => Some(Self::App),
            "api" => Some(Self::Api),
            "action" | "actions" => Some(Self::Action),
            "config" => Some(Self::Config),
            "control" => Some(Self::Control),
            "renderer" | "render" => Some(Self::Renderer),
            "input" | "keys" => Some(Self::Input),
            "scroll" => Some(Self::Scroll),
            "scrollback" => Some(Self::Scrollback),
            "stats" | "render-stats" => Some(Self::Stats),
            "gpu" => Some(Self::Gpu),
            _ => None,
        }
    }
}

const NORMAL: u32 = Topic::App.bit()
    | Topic::Api.bit()
    | Topic::Action.bit()
    | Topic::Config.bit()
    | Topic::Control.bit()
    | Topic::Renderer.bit();

#[derive(Debug, Default)]
struct Filter {
    mask: u32,
    unknown: Vec<String>,
}

fn parse(raw: Option<&str>) -> Filter {
    let Some(raw) = raw else {
        return Filter::default();
    };
    let raw = raw.trim();
    if raw.is_empty()
        || matches!(
            raw.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    {
        return Filter::default();
    }
    let mut filter = Filter::default();
    for token in raw
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
    {
        match token.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" | "all" => filter.mask |= NORMAL,
            token => match Topic::parse(token) {
                Some(topic) => filter.mask |= topic.bit(),
                None => filter.unknown.push(token.to_owned()),
            },
        }
    }
    filter
}

fn filter() -> &'static Filter {
    static FILTER: OnceLock<Filter> = OnceLock::new();
    FILTER.get_or_init(|| {
        let filter = parse(std::env::var("TEAL_DEBUG").ok().as_deref());
        for token in &filter.unknown {
            eprintln!("teal: warning: ignoring unknown TEAL_DEBUG topic `{token}`");
        }
        filter
    })
}

pub(crate) fn enabled(topic: Topic) -> bool {
    filter().mask & topic.bit() != 0
}

/// Write an opt-in debug message for `topic`.
macro_rules! debug {
    ($topic:ident, $($arg:tt)*) => {
        if $crate::diag::enabled($crate::diag::Topic::$topic) {
            eprintln!(
                "teal: debug[{}]: {}",
                $crate::diag::Topic::$topic.name(),
                format_args!($($arg)*),
            );
        }
    };
}

/// Write a recoverable runtime warning.
macro_rules! warn {
    ($($arg:tt)*) => {
        eprintln!("teal: warning: {}", format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn general_debug_excludes_verbose_topics() {
        for raw in [Some("1"), Some("true"), Some("all")] {
            let filter = parse(raw);
            assert!(filter.mask & Topic::Api.bit() != 0);
            assert!(filter.mask & Topic::Config.bit() != 0);
            assert!(filter.mask & Topic::Control.bit() != 0);
            assert_eq!(filter.mask & Topic::Input.bit(), 0);
            assert_eq!(filter.mask & Topic::Scroll.bit(), 0);
            assert_eq!(filter.mask & Topic::Stats.bit(), 0);
            assert_eq!(filter.mask & Topic::Gpu.bit(), 0);
        }
    }

    #[test]
    fn topics_can_be_selected_and_disabled() {
        let filter = parse(Some("api, scroll,render-stats"));
        assert!(filter.mask & Topic::Api.bit() != 0);
        assert!(filter.mask & Topic::Scroll.bit() != 0);
        assert!(filter.mask & Topic::Stats.bit() != 0);
        assert_eq!(filter.mask & Topic::Config.bit(), 0);
        for raw in [None, Some(""), Some("0"), Some("off")] {
            assert_eq!(parse(raw).mask, 0);
        }
    }

    #[test]
    fn unknown_topics_are_retained_for_warning() {
        let filter = parse(Some("api,wat"));
        assert_eq!(filter.mask, Topic::Api.bit());
        assert_eq!(filter.unknown, ["wat"]);
    }
}
