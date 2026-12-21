//! XDND source. Keep selection ownership and protocol events on a private
//! connection so the nested drag loop cannot consume winit's window events.
use super::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::time::{Duration, Instant};
use x11rb::{
    COPY_FROM_PARENT, CURRENT_TIME, NONE,
    connection::Connection,
    protocol::{Event, xproto::*},
    wrapper::ConnectionExt as _,
};

x11rb::atom_manager! {
    Atoms: AtomCookies {
        XdndAware, XdndEnter, XdndPosition, XdndStatus, XdndLeave, XdndDrop,
        XdndFinished, XdndTypeList, XdndActionList, XdndActionCopy, XdndActionMove,
        XdndSelection, TARGETS, INCR, UTF8_STRING,
    }
}

fn message(conn: &impl Connection, target: Window, kind: Atom, data: [u32; 5]) -> Result<()> {
    let event = ClientMessageEvent::new(32, target, kind, data);
    conn.send_event(false, target, EventMask::NO_EVENT, event)?;
    Ok(())
}

fn target_at(
    conn: &impl Connection,
    mut window: Window,
    aware: Atom,
    own: Window,
) -> Result<Option<(Window, u32)>> {
    let mut target = None;
    while window != NONE {
        if window == own {
            return Ok(None);
        }
        if let Some(version) = conn
            .get_property(false, window, aware, AtomEnum::ATOM, 0, 1)?
            .reply()?
            .value32()
            .and_then(|mut values| values.next())
            && version >= 3
        {
            target = Some((window, version.min(5)));
        }
        window = conn.query_pointer(window)?.reply()?.child;
    }
    Ok(target)
}

struct Increment {
    target: Window,
    property: Atom,
    format: Atom,
    index: usize,
    offset: usize,
}

pub(super) fn run(window: &winit::window::Window, offer: &Offer) -> Result<Outcome> {
    let own = match window.window_handle()?.as_raw() {
        RawWindowHandle::Xlib(handle) => handle.window as u32,
        RawWindowHandle::Xcb(handle) => handle.window.get(),
        _ => anyhow::bail!("no X11 drag source"),
    };
    drag(own, offer)
}

fn drag(own: Window, offer: &Offer) -> Result<Outcome> {
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let atoms = Atoms::new(&conn)?.reply()?;
    let source = conn.generate_id()?;
    conn.create_window(
        COPY_FROM_PARENT as u8,
        source,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        COPY_FROM_PARENT,
        &Default::default(),
    )?;
    let mut types = Vec::new();
    for (index, item) in offer.items.iter().enumerate() {
        types.push((conn.intern_atom(false, &item.mime)?.reply()?.atom, index));
        if item.mime.starts_with(b"text/plain") {
            types.push((atoms.UTF8_STRING, index));
        }
    }
    let names: Vec<_> = types.iter().map(|&(atom, _)| atom).collect();
    let mut actions = Vec::new();
    if offer.operations.copy {
        actions.push(atoms.XdndActionCopy);
    }
    if offer.operations.r#move {
        actions.push(atoms.XdndActionMove);
    }
    conn.change_property32(
        PropMode::REPLACE,
        source,
        atoms.XdndTypeList,
        AtomEnum::ATOM,
        &names,
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        source,
        atoms.XdndActionList,
        AtomEnum::ATOM,
        &actions,
    )?;
    conn.set_selection_owner(source, atoms.XdndSelection, CURRENT_TIME)?;
    let mut target = None;
    let mut accepted = NONE;
    let mut selected = 0;
    let mut dropped = None;
    let mut last_position = None;
    let mut transfers = Vec::<Increment>::new();
    const BLOCK: usize = 60 * 1024;
    loop {
        while let Some(event) = conn.poll_for_event()? {
            match event {
                Event::ClientMessage(e) if e.window == source => {
                    let data = e.data.as_data32();
                    let Some((dest, version)) = target else {
                        continue;
                    };
                    if data[0] != dest {
                        continue;
                    }
                    if e.type_ == atoms.XdndStatus {
                        accepted = if data[1] & 1 != 0 && actions.contains(&data[4]) {
                            data[4]
                        } else {
                            NONE
                        };
                    } else if e.type_ == atoms.XdndFinished && dropped.is_some() {
                        if version < 5 {
                            return Ok(Outcome::Dropped {
                                operation: Operation::None,
                                index: selected,
                            });
                        }
                        let action = if data[1] & 1 != 0 { data[2] } else { NONE };
                        let op = if action == atoms.XdndActionCopy && offer.operations.copy {
                            Operation::Copy
                        } else if action == atoms.XdndActionMove && offer.operations.r#move {
                            Operation::Move
                        } else {
                            Operation::None
                        };
                        return Ok(Outcome::confirmed(op, selected));
                    }
                }
                Event::SelectionRequest(e) if e.selection == atoms.XdndSelection => {
                    let mut property = if e.property == NONE {
                        e.target
                    } else {
                        e.property
                    };
                    if e.target == atoms.TARGETS {
                        let mut list = names.clone();
                        list.push(atoms.TARGETS);
                        conn.change_property32(
                            PropMode::REPLACE,
                            e.requestor,
                            property,
                            AtomEnum::ATOM,
                            &list,
                        )?;
                    } else if let Some(&(_, index)) =
                        types.iter().find(|&&(atom, _)| atom == e.target)
                    {
                        selected = index;
                        let data = &offer.items[index].data;
                        if data.len() <= BLOCK {
                            conn.change_property8(
                                PropMode::REPLACE,
                                e.requestor,
                                property,
                                e.target,
                                data,
                            )?;
                        } else if transfers.len() < 16 {
                            conn.change_window_attributes(
                                e.requestor,
                                &ChangeWindowAttributesAux::new()
                                    .event_mask(EventMask::PROPERTY_CHANGE),
                            )?;
                            conn.change_property32(
                                PropMode::REPLACE,
                                e.requestor,
                                property,
                                atoms.INCR,
                                &[data.len() as u32],
                            )?;
                            transfers.push(Increment {
                                target: e.requestor,
                                property,
                                format: e.target,
                                index,
                                offset: 0,
                            });
                        } else {
                            property = NONE;
                        }
                    } else {
                        property = NONE;
                    }
                    conn.send_event(
                        false,
                        e.requestor,
                        EventMask::NO_EVENT,
                        SelectionNotifyEvent {
                            response_type: SELECTION_NOTIFY_EVENT,
                            sequence: 0,
                            time: e.time,
                            requestor: e.requestor,
                            selection: e.selection,
                            target: e.target,
                            property,
                        },
                    )?;
                }
                Event::PropertyNotify(e) if e.state == Property::DELETE => {
                    if let Some(i) = transfers
                        .iter()
                        .position(|t| t.target == e.window && t.property == e.atom)
                    {
                        let t = &mut transfers[i];
                        let data = &offer.items[t.index].data;
                        let end = data.len().min(t.offset + BLOCK);
                        conn.change_property8(
                            PropMode::REPLACE,
                            t.target,
                            t.property,
                            t.format,
                            &data[t.offset..end],
                        )?;
                        if end == t.offset {
                            transfers.swap_remove(i);
                        } else {
                            t.offset = end;
                        }
                    }
                }
                Event::SelectionClear(_) => return Ok(Default::default()),
                _ => {}
            }
        }
        if let Some(deadline) = dropped {
            if Instant::now() >= deadline {
                return Ok(Default::default());
            }
        } else {
            let pointer = conn.query_pointer(root)?.reply()?;
            let down = pointer.mask.contains(KeyButMask::BUTTON1);
            let escape = conn.query_keymap()?.reply()?.keys[1] & 2 != 0;
            if escape || !down {
                let Some((dest, _)) = target else {
                    return Ok(Default::default());
                };
                if escape || accepted == NONE {
                    message(&conn, dest, atoms.XdndLeave, [source, 0, 0, 0, 0])?;
                    conn.flush()?;
                    return Ok(Default::default());
                }
                message(&conn, dest, atoms.XdndDrop, [source, 0, CURRENT_TIME, 0, 0])?;
                dropped = Some(Instant::now() + Duration::from_secs(30));
            } else {
                let next = target_at(&conn, pointer.child, atoms.XdndAware, own)?;
                if next != target {
                    if let Some((dest, _)) = target {
                        message(&conn, dest, atoms.XdndLeave, [source, 0, 0, 0, 0])?;
                    }
                    target = next;
                    accepted = NONE;
                    last_position = None;
                    if let Some((dest, version)) = target {
                        let mut enter =
                            [source, version << 24 | u32::from(names.len() > 3), 0, 0, 0];
                        for (slot, atom) in enter[2..].iter_mut().zip(&names) {
                            *slot = *atom;
                        }
                        message(&conn, dest, atoms.XdndEnter, enter)?;
                    }
                }
                let coords = (pointer.root_x as u16 as u32) << 16 | pointer.root_y as u16 as u32;
                let action = if offer.operations.r#move && pointer.mask.contains(KeyButMask::SHIFT)
                {
                    atoms.XdndActionMove
                } else {
                    actions[0]
                };
                if let Some((dest, _)) = target
                    && last_position != Some((coords, action))
                {
                    message(
                        &conn,
                        dest,
                        atoms.XdndPosition,
                        [source, 0, coords, CURRENT_TIME, action],
                    )?;
                    last_position = Some((coords, action));
                }
            }
        }
        conn.flush()?;
        std::thread::sleep(Duration::from_millis(if transfers.is_empty() {
            8
        } else {
            1
        }));
    }
}

#[test]
#[ignore = "requires a private Xvfb display; uses synthetic pointer events"]
fn xdnd_target_can_request_bytes_and_confirm_move() -> Result<()> {
    use crate::terminal::kitty::dnd::{Operations, OwnedItem};
    use x11rb::protocol::xtest::ConnectionExt as _;
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let a = Atoms::new(&conn)?.reply()?;
    let target = conn.generate_id()?;
    conn.create_window(
        0,
        target,
        root,
        0,
        0,
        160,
        160,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &Default::default(),
    )?;
    conn.change_property32(PropMode::REPLACE, target, a.XdndAware, AtomEnum::ATOM, &[5])?;
    conn.map_window(target)?;
    conn.warp_pointer(NONE, root, 0, 0, 0, 0, 80, 80)?;
    conn.xtest_fake_input(BUTTON_PRESS_EVENT, 1, 0, root, 0, 0, 0)?
        .check()?;
    let worker = std::thread::spawn(|| {
        drag(
            NONE,
            &Offer {
                operations: Operations {
                    copy: false,
                    r#move: true,
                },
                items: vec![OwnedItem {
                    mime: b"text/plain".to_vec(),
                    data: b"example".to_vec(),
                }],
            },
        )
    });
    let mut source = NONE;
    loop {
        match conn.wait_for_event()? {
            Event::ClientMessage(e) if e.type_ == a.XdndPosition => {
                source = e.data.as_data32()[0];
                message(
                    &conn,
                    source,
                    a.XdndStatus,
                    [target, 1, 0, 0, a.XdndActionMove],
                )?;
                conn.flush()?;
                std::thread::sleep(Duration::from_millis(50));
                conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, root, 0, 0, 0)?;
            }
            Event::ClientMessage(e) if e.type_ == a.XdndDrop => {
                conn.convert_selection(
                    target,
                    a.XdndSelection,
                    a.UTF8_STRING,
                    a.UTF8_STRING,
                    CURRENT_TIME,
                )?;
            }
            Event::SelectionNotify(e) => {
                assert_eq!(
                    conn.get_property(true, target, e.property, AtomEnum::ANY, 0, 1024)?
                        .reply()?
                        .value,
                    b"example"
                );
                message(
                    &conn,
                    source,
                    a.XdndFinished,
                    [target, 1, a.XdndActionMove, 0, 0],
                )?;
                conn.flush()?;
                break;
            }
            _ => {}
        }
        conn.flush()?;
    }
    assert_eq!(
        worker.join().unwrap()?,
        Outcome::confirmed(Operation::Move, 0)
    );
    Ok(())
}
