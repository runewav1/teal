//! The VT parser state-transition table.
//!
//! This is a port of `src/terminal/parse_table.zig`.
//!
//! The table is based on the vt100.net state machine
//! (<https://vt100.net/emu/dec_ansi_parser>) with the modification that
//! `csi_param` accepts `:` for SGR parameters.
//!
//! # Divergence from Ghostty
//!
//! Ghostty generates an exactly-sized table at comptime. Rust has no
//! equivalent reflection over enum fields, so the table is a dense
//! `[u8][14]` array initialized once with [`std::sync::LazyLock`]. Every
//! entry is still filled, and the resulting values are identical.

use std::sync::LazyLock;

use super::parser::{State, TransitionAction};

/// One transition: the next state and the action to take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    pub state: State,
    pub action: TransitionAction,
}

/// The state-transition table, indexed by input byte and then source state.
pub type Table = [[Transition; STATE_COUNT]; 256];

/// The number of parser states.
pub const STATE_COUNT: usize = State::ALL.len();

static TABLE: LazyLock<Table> = LazyLock::new(generate);

/// Return the state-transition table.
pub fn table() -> &'static Table {
    &TABLE
}

const fn transition(state: State, action: TransitionAction) -> Transition {
    Transition { state, action }
}

fn single(table: &mut Table, c: u8, source: State, dest: State, action: TransitionAction) {
    table[usize::from(c)][source as usize] = transition(dest, action);
}

fn range(
    table: &mut Table,
    from: u8,
    to: u8,
    source: State,
    dest: State,
    action: TransitionAction,
) {
    for c in from..=to {
        single(table, c, source, dest, action);
    }
}

fn generate() -> Table {
    let mut table = [[transition(State::Ground, TransitionAction::None); STATE_COUNT]; 256];

    // Unmatched inputs stay in their current state with no action.
    for row in &mut table {
        for (index, entry) in row.iter_mut().enumerate() {
            entry.state = State::from_index(index);
        }
    }

    // Anywhere transitions apply to every source state first, so the
    // state-specific blocks below can override them.
    for source in State::ALL {
        single(
            &mut table,
            0x18,
            source,
            State::Ground,
            TransitionAction::Execute,
        );
        single(
            &mut table,
            0x1A,
            source,
            State::Ground,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x80,
            0x8F,
            source,
            State::Ground,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x91,
            0x97,
            source,
            State::Ground,
            TransitionAction::Execute,
        );
        single(
            &mut table,
            0x99,
            source,
            State::Ground,
            TransitionAction::Execute,
        );
        single(
            &mut table,
            0x9A,
            source,
            State::Ground,
            TransitionAction::Execute,
        );
        single(
            &mut table,
            0x9C,
            source,
            State::Ground,
            TransitionAction::None,
        );

        // Anywhere => escape.
        single(
            &mut table,
            0x1B,
            source,
            State::Escape,
            TransitionAction::None,
        );

        // Anywhere => sos_pm_apc_string.
        single(
            &mut table,
            0x98,
            source,
            State::SosPmApcString,
            TransitionAction::None,
        );
        single(
            &mut table,
            0x9E,
            source,
            State::SosPmApcString,
            TransitionAction::None,
        );
        single(
            &mut table,
            0x9F,
            source,
            State::SosPmApcString,
            TransitionAction::None,
        );

        // Anywhere => csi_entry.
        single(
            &mut table,
            0x9B,
            source,
            State::CsiEntry,
            TransitionAction::None,
        );

        // Anywhere => dcs_entry.
        single(
            &mut table,
            0x90,
            source,
            State::DcsEntry,
            TransitionAction::None,
        );

        // Anywhere => osc_string.
        single(
            &mut table,
            0x9D,
            source,
            State::OscString,
            TransitionAction::None,
        );
    }

    // ground
    {
        let source = State::Ground;
        single(
            &mut table,
            0x19,
            source,
            State::Ground,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x00,
            0x17,
            source,
            State::Ground,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            State::Ground,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x20,
            0x7F,
            source,
            State::Ground,
            TransitionAction::Print,
        );
    }

    // escape_intermediate
    {
        let source = State::EscapeIntermediate;
        single(&mut table, 0x19, source, source, TransitionAction::Execute);
        range(
            &mut table,
            0x00,
            0x17,
            source,
            source,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x20,
            0x2F,
            source,
            source,
            TransitionAction::Collect,
        );
        single(&mut table, 0x7F, source, source, TransitionAction::Ignore);

        // => ground
        range(
            &mut table,
            0x30,
            0x7E,
            source,
            State::Ground,
            TransitionAction::EscDispatch,
        );
    }

    // sos_pm_apc_string
    {
        let source = State::SosPmApcString;
        single(&mut table, 0x19, source, source, TransitionAction::ApcPut);
        range(
            &mut table,
            0x00,
            0x17,
            source,
            source,
            TransitionAction::ApcPut,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::ApcPut,
        );
        range(
            &mut table,
            0x20,
            0x7F,
            source,
            source,
            TransitionAction::ApcPut,
        );
    }

    // escape
    {
        let source = State::Escape;
        single(&mut table, 0x19, source, source, TransitionAction::Execute);
        range(
            &mut table,
            0x00,
            0x17,
            source,
            source,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::Execute,
        );
        single(&mut table, 0x7F, source, source, TransitionAction::Ignore);

        // => ground
        range(
            &mut table,
            0x30,
            0x4F,
            source,
            State::Ground,
            TransitionAction::EscDispatch,
        );
        range(
            &mut table,
            0x51,
            0x57,
            source,
            State::Ground,
            TransitionAction::EscDispatch,
        );
        range(
            &mut table,
            0x60,
            0x7E,
            source,
            State::Ground,
            TransitionAction::EscDispatch,
        );
        single(
            &mut table,
            0x59,
            source,
            State::Ground,
            TransitionAction::EscDispatch,
        );
        single(
            &mut table,
            0x5A,
            source,
            State::Ground,
            TransitionAction::EscDispatch,
        );
        single(
            &mut table,
            0x5C,
            source,
            State::Ground,
            TransitionAction::EscDispatch,
        );

        // => escape_intermediate
        range(
            &mut table,
            0x20,
            0x2F,
            source,
            State::EscapeIntermediate,
            TransitionAction::Collect,
        );

        // => sos_pm_apc_string
        single(
            &mut table,
            0x58,
            source,
            State::SosPmApcString,
            TransitionAction::None,
        );
        single(
            &mut table,
            0x5E,
            source,
            State::SosPmApcString,
            TransitionAction::None,
        );
        single(
            &mut table,
            0x5F,
            source,
            State::SosPmApcString,
            TransitionAction::None,
        );

        // => dcs_entry
        single(
            &mut table,
            0x50,
            source,
            State::DcsEntry,
            TransitionAction::None,
        );

        // => csi_entry
        single(
            &mut table,
            0x5B,
            source,
            State::CsiEntry,
            TransitionAction::None,
        );

        // => osc_string
        single(
            &mut table,
            0x5D,
            source,
            State::OscString,
            TransitionAction::None,
        );
    }

    // dcs_entry
    {
        let source = State::DcsEntry;
        single(&mut table, 0x19, source, source, TransitionAction::Ignore);
        range(
            &mut table,
            0x00,
            0x17,
            source,
            source,
            TransitionAction::Ignore,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::Ignore,
        );
        single(&mut table, 0x7F, source, source, TransitionAction::Ignore);

        // => dcs_intermediate
        range(
            &mut table,
            0x20,
            0x2F,
            source,
            State::DcsIntermediate,
            TransitionAction::Collect,
        );

        // => dcs_ignore
        single(
            &mut table,
            0x3A,
            source,
            State::DcsIgnore,
            TransitionAction::None,
        );

        // => dcs_param
        range(
            &mut table,
            0x30,
            0x39,
            source,
            State::DcsParam,
            TransitionAction::Param,
        );
        single(
            &mut table,
            0x3B,
            source,
            State::DcsParam,
            TransitionAction::Param,
        );
        range(
            &mut table,
            0x3C,
            0x3F,
            source,
            State::DcsParam,
            TransitionAction::Collect,
        );

        // => dcs_passthrough
        range(
            &mut table,
            0x40,
            0x7E,
            source,
            State::DcsPassthrough,
            TransitionAction::None,
        );
    }

    // dcs_intermediate
    {
        let source = State::DcsIntermediate;
        single(&mut table, 0x19, source, source, TransitionAction::Ignore);
        range(
            &mut table,
            0x00,
            0x17,
            source,
            source,
            TransitionAction::Ignore,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::Ignore,
        );
        range(
            &mut table,
            0x20,
            0x2F,
            source,
            source,
            TransitionAction::Collect,
        );
        single(&mut table, 0x7F, source, source, TransitionAction::Ignore);

        // => dcs_ignore
        range(
            &mut table,
            0x30,
            0x3F,
            source,
            State::DcsIgnore,
            TransitionAction::None,
        );

        // => dcs_passthrough
        range(
            &mut table,
            0x40,
            0x7E,
            source,
            State::DcsPassthrough,
            TransitionAction::None,
        );
    }

    // dcs_ignore
    {
        let source = State::DcsIgnore;
        single(&mut table, 0x19, source, source, TransitionAction::Ignore);
        range(
            &mut table,
            0x00,
            0x17,
            source,
            source,
            TransitionAction::Ignore,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::Ignore,
        );

        // High bytes are ignored payload data, overriding the "anywhere"
        // C1 transitions. In dcs_ignore the additional concern is that a
        // UTF-8 payload in an ignored DCS could otherwise begin a live
        // sequence mid-string (e.g. 0x9B => csi_entry).
        range(
            &mut table,
            0x80,
            0xFF,
            source,
            source,
            TransitionAction::Ignore,
        );
    }

    // dcs_param
    {
        let source = State::DcsParam;
        single(&mut table, 0x19, source, source, TransitionAction::Ignore);
        range(
            &mut table,
            0x00,
            0x17,
            source,
            source,
            TransitionAction::Ignore,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::Ignore,
        );
        range(
            &mut table,
            0x30,
            0x39,
            source,
            source,
            TransitionAction::Param,
        );
        single(&mut table, 0x3B, source, source, TransitionAction::Param);
        single(&mut table, 0x7F, source, source, TransitionAction::Ignore);

        // => dcs_ignore
        single(
            &mut table,
            0x3A,
            source,
            State::DcsIgnore,
            TransitionAction::None,
        );
        range(
            &mut table,
            0x3C,
            0x3F,
            source,
            State::DcsIgnore,
            TransitionAction::None,
        );

        // => dcs_intermediate
        range(
            &mut table,
            0x20,
            0x2F,
            source,
            State::DcsIntermediate,
            TransitionAction::Collect,
        );

        // => dcs_passthrough
        range(
            &mut table,
            0x40,
            0x7E,
            source,
            State::DcsPassthrough,
            TransitionAction::None,
        );
    }

    // dcs_passthrough
    {
        let source = State::DcsPassthrough;
        single(&mut table, 0x19, source, source, TransitionAction::Put);
        range(
            &mut table,
            0x00,
            0x17,
            source,
            source,
            TransitionAction::Put,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::Put,
        );
        range(
            &mut table,
            0x20,
            0x7E,
            source,
            source,
            TransitionAction::Put,
        );
        single(&mut table, 0x7F, source, source, TransitionAction::Ignore);

        // High bytes are payload data, overriding the "anywhere" C1
        // transitions. This includes 0x9C (8-bit ST) because a raw 0x9C is
        // indistinguishable from a UTF-8 continuation byte; DCS strings
        // terminate via 7-bit ST and abort via CAN/SUB.
        range(
            &mut table,
            0x80,
            0xFF,
            source,
            source,
            TransitionAction::Put,
        );
    }

    // csi_param
    {
        let source = State::CsiParam;
        single(&mut table, 0x19, source, source, TransitionAction::Execute);
        range(
            &mut table,
            0x00,
            0x17,
            source,
            source,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x30,
            0x39,
            source,
            source,
            TransitionAction::Param,
        );
        single(&mut table, 0x3A, source, source, TransitionAction::Param);
        single(&mut table, 0x3B, source, source, TransitionAction::Param);
        single(&mut table, 0x7F, source, source, TransitionAction::Ignore);

        // => ground
        range(
            &mut table,
            0x40,
            0x7E,
            source,
            State::Ground,
            TransitionAction::CsiDispatch,
        );

        // => csi_ignore
        range(
            &mut table,
            0x3C,
            0x3F,
            source,
            State::CsiIgnore,
            TransitionAction::None,
        );

        // => csi_intermediate
        range(
            &mut table,
            0x20,
            0x2F,
            source,
            State::CsiIntermediate,
            TransitionAction::Collect,
        );
    }

    // csi_ignore
    {
        let source = State::CsiIgnore;
        single(&mut table, 0x19, source, source, TransitionAction::Execute);
        range(
            &mut table,
            0x00,
            0x17,
            source,
            source,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x20,
            0x3F,
            source,
            source,
            TransitionAction::Ignore,
        );
        single(&mut table, 0x7F, source, source, TransitionAction::Ignore);

        // => ground
        range(
            &mut table,
            0x40,
            0x7E,
            source,
            State::Ground,
            TransitionAction::None,
        );
    }

    // csi_intermediate
    {
        let source = State::CsiIntermediate;
        single(&mut table, 0x19, source, source, TransitionAction::Execute);
        range(
            &mut table,
            0x00,
            0x17,
            source,
            source,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x20,
            0x2F,
            source,
            source,
            TransitionAction::Collect,
        );
        single(&mut table, 0x7F, source, source, TransitionAction::Ignore);

        // => ground
        range(
            &mut table,
            0x40,
            0x7E,
            source,
            State::Ground,
            TransitionAction::CsiDispatch,
        );

        // => csi_ignore
        range(
            &mut table,
            0x30,
            0x3F,
            source,
            State::CsiIgnore,
            TransitionAction::None,
        );
    }

    // csi_entry
    {
        let source = State::CsiEntry;
        single(&mut table, 0x19, source, source, TransitionAction::Execute);
        range(
            &mut table,
            0x00,
            0x17,
            source,
            source,
            TransitionAction::Execute,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::Execute,
        );
        single(&mut table, 0x7F, source, source, TransitionAction::Ignore);

        // => ground
        range(
            &mut table,
            0x40,
            0x7E,
            source,
            State::Ground,
            TransitionAction::CsiDispatch,
        );

        // => csi_ignore
        single(
            &mut table,
            0x3A,
            source,
            State::CsiIgnore,
            TransitionAction::None,
        );

        // => csi_intermediate
        range(
            &mut table,
            0x20,
            0x2F,
            source,
            State::CsiIntermediate,
            TransitionAction::Collect,
        );

        // => csi_param
        range(
            &mut table,
            0x30,
            0x39,
            source,
            State::CsiParam,
            TransitionAction::Param,
        );
        single(
            &mut table,
            0x3B,
            source,
            State::CsiParam,
            TransitionAction::Param,
        );
        range(
            &mut table,
            0x3C,
            0x3F,
            source,
            State::CsiParam,
            TransitionAction::Collect,
        );
    }

    // osc_string
    {
        let source = State::OscString;
        single(&mut table, 0x19, source, source, TransitionAction::Ignore);
        range(
            &mut table,
            0x00,
            0x06,
            source,
            source,
            TransitionAction::Ignore,
        );
        range(
            &mut table,
            0x08,
            0x17,
            source,
            source,
            TransitionAction::Ignore,
        );
        range(
            &mut table,
            0x1C,
            0x1F,
            source,
            source,
            TransitionAction::Ignore,
        );
        range(
            &mut table,
            0x20,
            0xFF,
            source,
            source,
            TransitionAction::OscPut,
        );

        // XTerm accepts either BEL or ST for terminating OSC sequences, and
        // uses the same terminator for replies.
        single(
            &mut table,
            0x07,
            source,
            State::Ground,
            TransitionAction::None,
        );
    }

    // ESC after a payload starts either ST or a replacement escape sequence.
    // Match Escape for the replacement byte and consume `\` as part of ST.
    for (string, escape) in [
        (State::DcsPassthrough, State::DcsEscape),
        (State::OscString, State::OscEscape),
        (State::SosPmApcString, State::ApcEscape),
    ] {
        for transitions in &mut table {
            transitions[escape as usize] = transitions[State::Escape as usize];
        }
        single(&mut table, 0x1B, string, escape, TransitionAction::None);
        single(
            &mut table,
            b'\\',
            escape,
            State::Ground,
            TransitionAction::None,
        );
    }

    table
}

#[cfg(test)]
mod tests {
    use super::*;
    use State::DcsIgnore;
    use State::DcsPassthrough;

    #[test]
    fn table_initializes() {
        // Force the lazy table to be created.
        let _ = table();
    }

    #[test]
    fn dcs_passthrough_high_bytes_are_payload_data() {
        for c in 0x80..=0xFFu8 {
            let entry = table()[usize::from(c)][DcsPassthrough as usize];
            assert_eq!(DcsPassthrough, entry.state);
            assert_eq!(TransitionAction::Put, entry.action);
        }
    }

    #[test]
    fn dcs_ignore_high_bytes_are_ignored_payload_data() {
        for c in 0x80..=0xFFu8 {
            let entry = table()[usize::from(c)][DcsIgnore as usize];
            assert_eq!(DcsIgnore, entry.state);
            assert_eq!(TransitionAction::Ignore, entry.action);
        }
    }

    #[test]
    fn dcs_passthrough_esc_can_and_sub_still_exit() {
        let esc = table()[0x1B][DcsPassthrough as usize];
        assert_eq!(State::DcsEscape, esc.state);

        let can = table()[0x18][DcsPassthrough as usize];
        assert_eq!(State::Ground, can.state);

        let sub = table()[0x1A][DcsPassthrough as usize];
        assert_eq!(State::Ground, sub.state);
    }
}
