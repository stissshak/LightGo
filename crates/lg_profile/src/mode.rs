//! The perf overlay's three states, cycled with F3 and chosen in the pause menu.

/// How much of the perf overlay the client shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayMode {
    /// Nothing.
    Off,
    /// One line: FPS, frame time, 1% low and the network status (the old "Show FPS").
    #[default]
    Fps,
    /// The full panel: frame-time graph, CPU per phase, GPU per pass, counts, resolution.
    Detailed,
}

impl OverlayMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Fps, Self::Detailed];

    /// The next mode (F3): Off -> FPS -> Detailed -> Off.
    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Fps,
            Self::Fps => Self::Detailed,
            Self::Detailed => Self::Off,
        }
    }

    /// The previous mode (the menu's Left key).
    #[must_use]
    pub fn prev(self) -> Self {
        match self {
            Self::Off => Self::Detailed,
            Self::Fps => Self::Off,
            Self::Detailed => Self::Fps,
        }
    }

    /// Name in settings files and environment variables: `off`, `fps`, `detailed`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Fps => "fps",
            Self::Detailed => "detailed",
        }
    }

    /// Text for menus: `Off`, `FPS`, `Detailed`.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Fps => "FPS",
            Self::Detailed => "Detailed",
        }
    }

    /// Parse [`OverlayMode::name`] (case-insensitive); also accepts the old boolean
    /// "Show FPS" spellings (`true`/`on`/`1` = FPS, `false`/`0` = Off).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "off" | "false" | "0" | "none" => Some(Self::Off),
            "fps" | "on" | "true" | "1" => Some(Self::Fps),
            "detailed" | "full" | "2" => Some(Self::Detailed),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f3_cycles_through_all_modes_and_back() {
        let mut m = OverlayMode::Off;
        let mut seen = Vec::new();
        for _ in 0..3 {
            m = m.next();
            seen.push(m);
        }
        assert_eq!(
            seen,
            [OverlayMode::Fps, OverlayMode::Detailed, OverlayMode::Off]
        );
        for m in OverlayMode::ALL {
            assert_eq!(m.next().prev(), m);
        }
    }

    #[test]
    fn names_round_trip_and_accept_old_booleans() {
        for m in OverlayMode::ALL {
            assert_eq!(OverlayMode::from_name(m.name()), Some(m));
            assert_eq!(OverlayMode::from_name(&m.label().to_uppercase()), Some(m));
        }
        assert_eq!(OverlayMode::from_name("true"), Some(OverlayMode::Fps));
        assert_eq!(OverlayMode::from_name("false"), Some(OverlayMode::Off));
        assert_eq!(OverlayMode::from_name("bogus"), None);
        assert_eq!(OverlayMode::default(), OverlayMode::Fps);
    }
}
