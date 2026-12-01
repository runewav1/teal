//! A set of terminal screens (primary and alternate).
//!
//! This is a port of `src/terminal/ScreenSet.zig`.
//!
//! # Divergence from Ghostty
//!
//! Ghostty stores owned screen pointers and an active pointer. Rust owns the
//! screens in fixed slots and tracks the active key instead, which avoids
//! aliasing and keeps the two screens independently borrowable.

use super::screen::{Options, Screen};

/// The possible keys for screens in the set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// The primary screen.
    Primary,
    /// The alternate screen.
    Alternate,
}

impl Key {
    const fn index(self) -> usize {
        match self {
            Self::Primary => 0,
            Self::Alternate => 1,
        }
    }
}

/// A set of terminal screens with one active screen.
pub struct ScreenSet {
    active_key: Key,
    screens: [Option<Screen>; 2],
    generations: [usize; 2],
}

impl ScreenSet {
    /// Initialize a set with only the primary screen.
    pub fn init(opts: Options) -> Result<Self, super::screen::InitError> {
        let primary = Screen::init(opts)?;
        Ok(Self {
            active_key: Key::Primary,
            screens: [Some(primary), None],
            generations: [0, 0],
        })
    }

    /// Release all screens. Owned Rust values are released on drop.
    pub fn deinit(self) {}

    /// Get the screen for the given key, if initialized.
    pub const fn get(&self, key: Key) -> Option<&Screen> {
        self.screens[key.index()].as_ref()
    }

    /// Get the mutable screen for the given key, if initialized.
    pub const fn get_mut(&mut self, key: Key) -> Option<&mut Screen> {
        self.screens[key.index()].as_mut()
    }

    /// Get the current generation for the given screen key.
    pub const fn generation(&self, key: Key) -> usize {
        self.generations[key.index()]
    }

    /// Get the screen for the given key, initializing it if necessary.
    pub fn get_init(
        &mut self,
        key: Key,
        opts: Options,
    ) -> Result<&mut Screen, super::screen::InitError> {
        let index = key.index();
        if self.screens[index].is_none() {
            self.screens[index] = Some(Screen::init(opts)?);
        }
        Ok(self.screens[index].as_mut().expect("screen initialized"))
    }

    /// Remove a key from the set. The primary screen cannot be removed.
    pub fn remove(&mut self, key: Key) {
        assert!(key != Key::Primary, "cannot remove the primary screen");
        let index = key.index();
        if let Some(screen) = self.screens[index].take() {
            screen.deinit();
            self.generations[index] = self.generations[index].wrapping_add(1);
            if self.active_key == key {
                self.active_key = Key::Primary;
            }
        }
    }

    /// Switch the active screen to the given key. It must be initialized.
    pub fn switch_to(&mut self, key: Key) {
        assert!(
            self.screens[key.index()].is_some(),
            "screen not initialized"
        );
        self.active_key = key;
    }

    /// The key of the currently active screen.
    pub const fn active_key(&self) -> Key {
        self.active_key
    }

    /// The currently active screen.
    pub const fn active(&self) -> &Screen {
        self.screens[self.active_key.index()]
            .as_ref()
            .expect("active screen initialized")
    }

    /// The currently active screen, mutably.
    pub const fn active_mut(&mut self) -> &mut Screen {
        self.screens[self.active_key.index()]
            .as_mut()
            .expect("active screen initialized")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Options {
        Options::default()
    }

    #[test]
    fn screen_set() {
        let mut set = ScreenSet::init(options()).unwrap();
        assert_eq!(Key::Primary, set.active_key());
        assert_eq!(0, set.generation(Key::Primary));
        assert_eq!(0, set.generation(Key::Alternate));

        set.get_init(Key::Alternate, options()).unwrap();
        assert_eq!(0, set.generation(Key::Alternate));

        set.switch_to(Key::Alternate);
        assert_eq!(Key::Alternate, set.active_key());
    }

    #[test]
    fn screen_set_generations() {
        let mut set = ScreenSet::init(options()).unwrap();

        assert_eq!(0, set.generation(Key::Primary));
        assert_eq!(0, set.generation(Key::Alternate));

        // A no-op removal doesn't change the generation.
        set.remove(Key::Alternate);
        assert_eq!(0, set.generation(Key::Alternate));

        // Initializing a screen doesn't change the generation.
        set.get_init(Key::Alternate, options()).unwrap();
        assert_eq!(0, set.generation(Key::Alternate));

        let alternate_generation = set.generation(Key::Alternate);
        set.remove(Key::Alternate);
        assert_eq!(
            alternate_generation.wrapping_add(1),
            set.generation(Key::Alternate)
        );

        // Reinitializing keeps the generation from the last removal so stale
        // handles can distinguish the new screen from the destroyed one.
        set.get_init(Key::Alternate, options()).unwrap();
        assert_eq!(
            alternate_generation.wrapping_add(1),
            set.generation(Key::Alternate)
        );
        assert_eq!(0, set.generation(Key::Primary));
    }
}
