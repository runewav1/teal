//! Kitty graphics snapshot records.
//!
//! This is a port of `src/terminal/snapshot/kitty.zig`.
//!
//! Three optional record kinds carry one screen's graphics:
//!
//! - `KITTY_IMAGE_STORAGE` after a screen's SCREEN/PAGE records holds the
//!   screen's images, the placements pinned to those pages, and any in-progress
//!   chunked load.
//! - `KITTY_IMAGE_PAGE_PLACEMENTS` after a history PAGE holds the placements
//!   pinned to that page.
//! - `KITTY_IMAGE_PAYLOAD` anywhere after READY holds one image's or one
//!   animation frame's pixels.
//!
//! Images are written oldest first and placements are ordered so parents
//! precede relative children. Pixels are ordered so what the reader can see
//! arrives first.
//!
//! # Divergence from Ghostty
//!
//! The upstream `ScreenPlan` borrows the live screen and image storage. This
//! port snapshots the values it needs while planning, which keeps the plan
//! independent of later mutable borrows. Pixel payloads are cloned into the
//! plan; the wire format is unchanged.

use std::collections::HashMap;

use super::io;
use super::record::{self, Tag};
use super::{Error, Result, ScreenKey, screen_key_code, screen_key_from_code};
use crate::terminal::kitty::graphics_animation::{Animation, Frame, State};
use crate::terminal::kitty::graphics_command::{
    AnimationFrameLoading, Background, CompositionMode, Compression, CursorMovement, Display,
    Format, Medium, Quiet, Response, Transmission, Usage,
};
use crate::terminal::kitty::graphics_image::{Data, Image, LoadingImage};
use crate::terminal::kitty::graphics_storage::{
    ImageStorage, Location, PendingImage, Placement, PlacementId, PlacementIdTag, PlacementKey,
    Relative,
};
use crate::terminal::pagelist::{NodeId, Pin};
use crate::terminal::point::Tag as PointTag;
use crate::terminal::screen::Screen;

const HEADER_LEN: usize = 18;

fn decode_key(reader: &mut io::Reader<'_>) -> Result<ScreenKey> {
    screen_key_from_code(reader.read_int::<u16>()?).ok_or(Error::UnexpectedKittyKey)
}

fn encode_key(out: &mut Vec<u8>, key: ScreenKey) {
    io::write_int(out, screen_key_code(key));
}

const fn format_code(format: Format) -> u8 {
    match format {
        Format::Rgb => 0,
        Format::Rgba => 1,
        Format::Png => 2,
        Format::GrayAlpha => 3,
        Format::Gray => 4,
    }
}

const fn format_from_code(raw: u8) -> Option<Format> {
    match raw {
        0 => Some(Format::Rgb),
        1 => Some(Format::Rgba),
        2 => Some(Format::Png),
        3 => Some(Format::GrayAlpha),
        4 => Some(Format::Gray),
        _ => None,
    }
}

const fn compression_code(value: Compression) -> u8 {
    match value {
        Compression::None => 0,
        Compression::ZlibDeflate => 1,
    }
}

const fn compression_from_code(raw: u8) -> Option<Compression> {
    match raw {
        0 => Some(Compression::None),
        1 => Some(Compression::ZlibDeflate),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ImageFlags {
    transient: bool,
    implicit_id: bool,
}

impl ImageFlags {
    const fn encode(self) -> u8 {
        (self.transient as u8) | ((self.implicit_id as u8) << 1)
    }

    const fn decode(raw: u8) -> Self {
        Self {
            transient: raw & 1 != 0,
            implicit_id: raw & 2 != 0,
        }
    }
}

fn image_len(width: u32, height: u32, format: Format) -> Option<usize> {
    if width == 0 || height == 0 || format == Format::Png {
        return None;
    }
    let bpp = Transmission::format_bpp(format) as usize;
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(bpp)
}

/// A planned placement.
#[derive(Debug, Clone)]
struct PlannedPlacement {
    key: PlacementKey,
    placement: Placement,
    depth: u32,
    root: Option<RootPin>,
}

#[derive(Debug, Clone, Copy)]
struct RootPin {
    node: NodeId,
    ordinal: u32,
    y: u16,
    x: u16,
}

fn key_cmp(lhs: PlacementKey, rhs: PlacementKey) -> std::cmp::Ordering {
    let lhs_tag = match lhs.placement_id.tag {
        PlacementIdTag::Internal => 0,
        PlacementIdTag::External => 1,
    };
    let rhs_tag = match rhs.placement_id.tag {
        PlacementIdTag::Internal => 0,
        PlacementIdTag::External => 1,
    };
    lhs.image_id
        .cmp(&rhs.image_id)
        .then_with(|| lhs_tag.cmp(&rhs_tag))
        .then_with(|| lhs.placement_id.id.cmp(&rhs.placement_id.id))
}

#[derive(Debug, Clone)]
struct ImageSnapshot {
    id: u32,
    number: u32,
    width: u32,
    height: u32,
    format: Format,
    flags: ImageFlags,
    data_len: usize,
    animation: Option<AnimationSnapshot>,
}

#[derive(Debug, Clone)]
struct AnimationSnapshot {
    state: State,
    max_loops: u32,
    current_loop: u32,
    current_index: u32,
    root_gap_ms: u32,
    frames: Vec<(u32, usize)>,
}

#[derive(Debug, Clone)]
struct PlannedPayload {
    image_id: u32,
    frame: u32,
    stage: Stage,
    node: Option<NodeId>,
    ordinal: u32,
    displayed: bool,
    image_index: u32,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Viewport,
    History,
    Remaining,
}

#[derive(Debug, Clone)]
struct LoadingSnapshot {
    image: ImageMeta,
    data: Vec<u8>,
    display: Option<Display>,
    frame: Option<crate::terminal::kitty::graphics_image::FrameContext>,
    quiet: Quiet,
    response: Response,
}

#[derive(Debug, Clone, Copy)]
struct ImageMeta {
    id: u32,
    number: u32,
    width: u32,
    height: u32,
    format: Format,
    compression: Compression,
    flags: ImageFlags,
}

impl LoadingSnapshot {
    fn from_loading(loading: &LoadingImage) -> Self {
        Self {
            image: ImageMeta {
                id: loading.image.id,
                number: loading.image.number,
                width: loading.image.width,
                height: loading.image.height,
                format: loading.image.format,
                compression: loading.image.compression,
                flags: ImageFlags {
                    transient: loading.image.metadata.transient,
                    implicit_id: loading.image.metadata.implicit_id,
                },
            },
            data: loading.data.clone(),
            display: loading.display,
            frame: loading.frame,
            quiet: loading.quiet,
            response: loading.response,
        }
    }
}

/// Everything needed to encode one screen's Kitty graphics records.
pub struct Plan {
    key: ScreenKey,
    next_image_id: u32,
    next_internal_placement_id: u32,
    images: Vec<ImageSnapshot>,
    resident: Vec<PlannedPlacement>,
    history: Vec<PlannedPlacement>,
    history_next: usize,
    first_resident: u32,
    payloads: Vec<PlannedPayload>,
    history_payloads: (usize, usize),
    payload_next: usize,
    loading: Option<LoadingSnapshot>,
}

impl Plan {
    /// Plan one screen's Kitty graphics records.
    pub fn init(screen: &Screen, key: ScreenKey) -> Option<Self> {
        let storage = &screen.kitty_images;
        if storage.images.is_empty() && storage.loading.is_none() {
            return None;
        }

        let mut images: Vec<&Image> = storage.images.values().collect();
        images.sort_by_key(|image| (image.generation, image.id));
        let image_snapshots: Vec<ImageSnapshot> =
            images.iter().map(|image| snapshot_image(image)).collect();

        let mut ordinals: HashMap<NodeId, u32> = HashMap::new();
        let first_resident_node = screen.pages.get_top_left(PointTag::Active).node;
        let mut first_resident = 0u32;
        let mut node = screen.pages.first();
        let mut ordinal = 0u32;
        while let Some(current) = node {
            if current == first_resident_node {
                first_resident = ordinal;
            }
            ordinals.insert(current, ordinal);
            ordinal += 1;
            node = screen.pages.node(current).next();
        }

        let mut resident = Vec::new();
        let mut history = Vec::new();
        for (key, placement) in &storage.placements {
            let Some(planned) = plan_placement(screen, storage, &ordinals, *key, placement) else {
                continue;
            };
            if let Some(root) = planned.root
                && root.ordinal < first_resident
            {
                history.push(planned);
                continue;
            }
            resident.push(planned);
        }
        resident.sort_by(|a, b| a.depth.cmp(&b.depth).then_with(|| key_cmp(a.key, b.key)));
        history.sort_by(|a, b| {
            let a_ordinal = a.root.map_or(0, |root| root.ordinal);
            let b_ordinal = b.root.map_or(0, |root| root.ordinal);
            b_ordinal
                .cmp(&a_ordinal)
                .then_with(|| a.depth.cmp(&b.depth))
                .then_with(|| key_cmp(a.key, b.key))
        });

        let mut payloads = plan_payloads(screen, &image_snapshots, &resident, &history);
        payloads.sort_by(|a, b| {
            a.stage
                .cmp(&b.stage)
                .then_with(|| b.ordinal.cmp(&a.ordinal))
                .then_with(|| b.displayed.cmp(&a.displayed))
                .then_with(|| a.image_index.cmp(&b.image_index))
                .then_with(|| a.frame.cmp(&b.frame))
        });
        let history_start = payloads
            .iter()
            .position(|payload| payload.stage != Stage::Viewport)
            .unwrap_or(payloads.len());
        let history_end = payloads
            .iter()
            .position(|payload| payload.stage == Stage::Remaining)
            .unwrap_or(payloads.len());

        Some(Self {
            key,
            next_image_id: storage.next_image_id,
            next_internal_placement_id: storage.next_internal_placement_id,
            images: image_snapshots,
            resident,
            history,
            history_next: 0,
            first_resident,
            payloads,
            history_payloads: (history_start, history_end),
            payload_next: history_start,
            loading: storage.loading.as_ref().map(LoadingSnapshot::from_loading),
        })
    }

    /// Encode the KITTY_IMAGE_STORAGE record.
    pub fn encode_storage(&self, destination: &mut record::Writer<'_>) -> Result<()> {
        let out = destination.begin(Tag::KITTY_IMAGE_STORAGE);
        encode_key(out, self.key);
        io::write_int(out, self.next_image_id);
        io::write_int(out, self.next_internal_placement_id);
        io::write_int(out, self.images.len() as u32);
        io::write_int(out, self.resident.len() as u32);
        out.push(u8::from(self.loading.is_some()));

        for image in &self.images {
            encode_image(out, image);
        }
        for planned in &self.resident {
            encode_placement(out, planned, PinContext::Storage(self.first_resident));
        }
        if let Some(loading) = &self.loading {
            encode_loading(out, loading);
        }
        destination.finish()
    }

    /// Encode payloads for images placed in the viewport.
    pub fn encode_viewport_payloads(&self, destination: &mut record::Writer<'_>) -> Result<()> {
        for payload in &self.payloads[0..self.history_payloads.0] {
            encode_payload_record(destination, self.key, payload)?;
        }
        Ok(())
    }

    /// Encode every payload not written by the viewport or history stage.
    pub fn encode_remaining_payloads(&self, destination: &mut record::Writer<'_>) -> Result<()> {
        assert_eq!(self.payload_next, self.history_payloads.1);
        for payload in &self.payloads[self.history_payloads.1..] {
            encode_payload_record(destination, self.key, payload)?;
        }
        Ok(())
    }

    /// Encode placements and first-placed payloads for one history page.
    pub fn encode_page_placements(
        &mut self,
        node: NodeId,
        destination: &mut record::Writer<'_>,
    ) -> Result<()> {
        let start = self.history_next;
        let mut end = start;
        while end < self.history.len() && self.history[end].root.map(|r| r.node) == Some(node) {
            end += 1;
        }
        if end > start {
            self.history_next = end;
            let out = destination.begin(Tag::KITTY_IMAGE_PAGE_PLACEMENTS);
            encode_key(out, self.key);
            io::write_int(out, (end - start) as u32);
            for planned in &self.history[start..end] {
                encode_placement(out, planned, PinContext::Page);
            }
            destination.finish()?;
        }

        while self.payload_next < self.history_payloads.1
            && self.payloads[self.payload_next].node == Some(node)
        {
            encode_payload_record(destination, self.key, &self.payloads[self.payload_next])?;
            self.payload_next += 1;
        }
        Ok(())
    }
}

fn snapshot_image(image: &Image) -> ImageSnapshot {
    ImageSnapshot {
        id: image.id,
        number: image.number,
        width: image.width,
        height: image.height,
        format: image.format,
        flags: ImageFlags {
            transient: image.metadata.transient,
            implicit_id: image.metadata.implicit_id,
        },
        data_len: image.data.len(),
        animation: image.animation.as_ref().map(|anim| AnimationSnapshot {
            state: anim.state,
            max_loops: anim.max_loops,
            current_loop: anim.current_loop,
            current_index: anim.current_index,
            root_gap_ms: anim.root_gap_ms,
            frames: anim
                .frames
                .iter()
                .map(|frame| (frame.gap_ms, frame.storage_size()))
                .collect(),
        }),
    }
}

fn plan_placement(
    screen: &Screen,
    storage: &ImageStorage,
    ordinals: &HashMap<NodeId, u32>,
    key: PlacementKey,
    placement: &Placement,
) -> Option<PlannedPlacement> {
    let mut depth = 0u32;
    let mut current = placement;
    loop {
        match current.location {
            Location::Relative(rel) => {
                depth += 1;
                if depth as usize > storage.placements.len() {
                    return None;
                }
                current = storage.placements.get(&rel.parent)?;
            }
            Location::Virtual => {
                return Some(PlannedPlacement {
                    key,
                    placement: *placement,
                    depth,
                    root: None,
                });
            }
            Location::Pin(pin_id) => {
                let pin = screen.pages.pin_get(pin_id);
                return Some(PlannedPlacement {
                    key,
                    placement: *placement,
                    depth,
                    root: Some(RootPin {
                        node: pin.node,
                        ordinal: *ordinals.get(&pin.node)?,
                        y: pin.y,
                        x: pin.x,
                    }),
                });
            }
        }
    }
}

fn plan_payloads(
    screen: &Screen,
    images: &[ImageSnapshot],
    resident: &[PlannedPlacement],
    history: &[PlannedPlacement],
) -> Vec<PlannedPayload> {
    let mut placed: HashMap<u32, (Stage, Option<NodeId>, u32)> = HashMap::new();
    for (group, stage) in [(resident, Stage::Remaining), (history, Stage::History)] {
        for planned in group {
            let candidate = match planned.root {
                None => (Stage::Viewport, None, 0),
                Some(root) => {
                    let pin = Pin::at(root.node, root.x, root.y);
                    if screen
                        .pages
                        .point_from_pin(PointTag::Viewport, pin)
                        .is_some()
                    {
                        (Stage::Viewport, None, 0)
                    } else if stage == Stage::History {
                        (Stage::History, Some(root.node), root.ordinal)
                    } else {
                        (Stage::Remaining, None, 0)
                    }
                }
            };
            placed
                .entry(planned.key.image_id)
                .and_modify(|existing| {
                    if candidate.0 < existing.0 {
                        *existing = candidate;
                    }
                })
                .or_insert(candidate);
        }
    }

    let mut result = Vec::new();
    for (index, image) in images.iter().enumerate() {
        let (stage, node, ordinal) =
            placed
                .get(&image.id)
                .copied()
                .unwrap_or((Stage::Remaining, None, 0));
        let displayed = image
            .animation
            .as_ref()
            .map_or(1, |anim| anim.current_index + 1);
        let frame_count = image
            .animation
            .as_ref()
            .map_or(1, |anim| anim.frames.len() as u32 + 1);
        for frame in 1..=frame_count {
            let bytes = payload_bytes(screen, image.id, frame);
            if let Some(bytes) = bytes {
                result.push(PlannedPayload {
                    image_id: image.id,
                    frame,
                    stage,
                    node,
                    ordinal,
                    displayed: frame == displayed,
                    image_index: index as u32,
                    bytes,
                });
            }
        }
    }
    result
}

fn payload_bytes(screen: &Screen, image_id: u32, frame: u32) -> Option<Vec<u8>> {
    let image = screen.kitty_images.images.get(&image_id)?;
    if frame == 1 {
        return image.data.bytes().map(|bytes| bytes.to_vec());
    }
    let animation = image.animation.as_ref()?;
    animation
        .frames
        .get(frame as usize - 2)
        .filter(|frame| !frame.is_pending())
        .map(|frame| frame.data.clone())
}

fn encode_image(out: &mut Vec<u8>, image: &ImageSnapshot) {
    io::write_int(out, image.id);
    io::write_int(out, image.number);
    io::write_int(out, image.width);
    io::write_int(out, image.height);
    out.push(format_code(image.format));
    out.push(image.flags.encode());
    io::write_int(out, image.data_len as u64);

    let Some(animation) = &image.animation else {
        out.push(0);
        return;
    };
    out.push(1);
    out.push(match animation.state {
        State::Stopped => 0,
        State::Loading => 1,
        State::Running => 2,
    });
    io::write_int(out, animation.max_loops);
    io::write_int(out, animation.current_loop);
    io::write_int(out, animation.current_index);
    io::write_int(out, animation.root_gap_ms);
    io::write_int(out, animation.frames.len() as u32);
    for (gap_ms, len) in &animation.frames {
        io::write_int(out, *gap_ms);
        io::write_int(out, *len as u64);
    }
}

#[derive(Clone, Copy)]
enum PinContext {
    Storage(u32),
    Page,
}

fn encode_placement_key(out: &mut Vec<u8>, key: PlacementKey) {
    io::write_int(out, key.image_id);
    out.push(match key.placement_id.tag {
        PlacementIdTag::Internal => 0,
        PlacementIdTag::External => 1,
    });
    io::write_int(out, key.placement_id.id);
}

fn encode_placement(out: &mut Vec<u8>, planned: &PlannedPlacement, context: PinContext) {
    let placement = &planned.placement;
    encode_placement_key(out, planned.key);
    match placement.location {
        Location::Pin(pin_id) => {
            out.push(0);
            if let PinContext::Storage(first) = context {
                let root = planned.root.expect("pin placement has a root");
                io::write_int(out, (root.ordinal - first) as u16);
                let _ = pin_id;
            }
            match planned.root {
                Some(root) => {
                    io::write_int(out, root.y);
                    io::write_int(out, root.x);
                }
                None => {
                    io::write_int(out, 0u16);
                    io::write_int(out, 0u16);
                }
            }
        }
        Location::Virtual => out.push(1),
        Location::Relative(rel) => {
            out.push(2);
            encode_placement_key(out, rel.parent);
            io::write_int(out, rel.horizontal_offset);
            io::write_int(out, rel.vertical_offset);
        }
    }
    io::write_int(out, placement.x_offset);
    io::write_int(out, placement.y_offset);
    io::write_int(out, placement.source_x);
    io::write_int(out, placement.source_y);
    io::write_int(out, placement.source_width);
    io::write_int(out, placement.source_height);
    io::write_int(out, placement.columns);
    io::write_int(out, placement.rows);
    io::write_int(out, placement.z);
}

fn encode_loading(out: &mut Vec<u8>, loading: &LoadingSnapshot) {
    let image = loading.image;
    io::write_int(out, image.id);
    io::write_int(out, image.number);
    io::write_int(out, image.width);
    io::write_int(out, image.height);
    out.push(format_code(image.format));
    out.push(compression_code(image.compression));
    out.push(image.flags.encode());
    out.push(match loading.quiet {
        Quiet::No => 0,
        Quiet::Ok => 1,
        Quiet::Failures => 2,
    });
    io::write_int(out, loading.response.id);
    io::write_int(out, loading.response.image_number);
    io::write_int(out, loading.response.placement_id);
    io::write_int(out, loading.response.frame);

    if let Some(display) = loading.display {
        out.push(1);
        for value in [
            display.image_id,
            display.image_number,
            display.placement_id,
            display.x,
            display.y,
            display.width,
            display.height,
            display.x_offset,
            display.y_offset,
            display.columns,
            display.rows,
        ] {
            io::write_int(out, value);
        }
        out.push(match display.cursor_movement {
            CursorMovement::After => 0,
            CursorMovement::None => 1,
        });
        out.push(u8::from(display.virtual_placement));
        io::write_int(out, display.parent_id);
        io::write_int(out, display.parent_placement_id);
        io::write_int(out, display.horizontal_offset);
        io::write_int(out, display.vertical_offset);
        io::write_int(out, display.z);
    } else {
        out.push(0);
    }

    if let Some(frame) = &loading.frame {
        let cmd = frame.cmd;
        let transmission = cmd.transmission;
        out.push(1);
        out.push(format_code(transmission.format));
        out.push(match transmission.medium {
            Medium::Direct => 0,
            Medium::File => 1,
            Medium::TemporaryFile => 2,
            Medium::SharedMemory => 3,
        });
        for value in [
            transmission.width,
            transmission.height,
            transmission.size,
            transmission.offset,
            transmission.image_id,
            transmission.image_number,
            transmission.placement_id,
        ] {
            io::write_int(out, value);
        }
        out.push(compression_code(transmission.compression));
        out.push(u8::from(transmission.more_chunks));
        io::write_int(out, transmission.usage.bits());
        io::write_int(out, cmd.x);
        io::write_int(out, cmd.y);
        io::write_int(out, cmd.create_frame);
        io::write_int(out, cmd.edit_frame);
        io::write_int(out, cmd.gap_ms);
        out.push(match cmd.composition_mode {
            CompositionMode::AlphaBlend => 0,
            CompositionMode::Overwrite => 1,
        });
        io::write_int(out, cmd.background.to_bits());
    } else {
        out.push(0);
    }

    io::write_int(out, loading.data.len() as u32);
    out.extend_from_slice(&loading.data);
}

fn encode_payload_record(
    destination: &mut record::Writer<'_>,
    key: ScreenKey,
    payload: &PlannedPayload,
) -> Result<()> {
    let out = destination.begin(Tag::KITTY_IMAGE_PAYLOAD);
    encode_key(out, key);
    io::write_int(out, payload.image_id);
    io::write_int(out, payload.frame);
    io::write_int(out, payload.bytes.len() as u64);
    debug_assert_eq!(HEADER_LEN, out.len());
    out.extend_from_slice(&payload.bytes);
    destination.finish()
}

/// The Kitty graphics a screen had at READY.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Images restored into the screen's storage.
    pub images: u32,
    /// Bytes of image and frame pixels that have not arrived yet.
    pub pending_bytes: u64,
}

impl Counts {
    /// Count the images and pending bytes in one storage.
    pub fn init(storage: &ImageStorage) -> Self {
        let mut result = Self::default();
        for image in storage.images.values() {
            result.images += 1;
            if image.data.is_pending() {
                result.pending_bytes += image.data.len() as u64;
            }
            if let Some(animation) = &image.animation {
                for frame in &animation.frames {
                    if frame.is_pending() {
                        result.pending_bytes += frame.pending_len as u64;
                    }
                }
            }
        }
        result
    }
}

/// Decode one KITTY_IMAGE_STORAGE record into `screen`.
pub fn decode_storage(
    reader: &mut record::Reader<'_>,
    record_header: record::Header,
    key: ScreenKey,
    screen: &mut Screen,
) -> Result<()> {
    if record_header.tag != Tag::KITTY_IMAGE_STORAGE {
        return Err(Error::UnexpectedRecordTag);
    }
    let mut payload = io::Reader::new(reader.payload());
    if decode_key(&mut payload)? != key {
        return Err(Error::UnexpectedKittyKey);
    }

    let next_image_id = payload.read_int::<u32>()?;
    let next_internal_placement_id = payload.read_int::<u32>()?;
    let image_count = payload.read_int::<u32>()?;
    let placement_count = payload.read_int::<u32>()?;
    let loading_present = payload.read_u8()?;

    for _ in 0..image_count {
        let decoded = decode_image(&mut payload)?;
        decoded.restore(screen)?;
    }

    let mut nodes: Vec<NodeId> = Vec::new();
    let mut node = screen.pages.first();
    while let Some(current) = node {
        nodes.push(current);
        node = screen.pages.node(current).next();
    }
    for _ in 0..placement_count {
        let decoded = decode_placement(&mut payload, false)?;
        decoded.restore(screen, Some(&nodes), None, None)?;
    }
    if loading_present != 0 {
        decode_loading(&mut payload, record_header.payload_len, screen)?;
    }
    if !payload.is_empty() {
        return Err(Error::PayloadNotExhausted);
    }

    screen.kitty_images.next_image_id = next_image_id;
    screen.kitty_images.next_internal_placement_id = next_internal_placement_id;
    Ok(())
}

struct DecodedImage {
    image: Image,
    animation: Option<Animation>,
    valid: bool,
}

fn decode_image(reader: &mut io::Reader<'_>) -> Result<DecodedImage> {
    let id = reader.read_int::<u32>()?;
    let number = reader.read_int::<u32>()?;
    let width = reader.read_int::<u32>()?;
    let height = reader.read_int::<u32>()?;
    let format = format_from_code(reader.read_u8()?);
    let flags = ImageFlags::decode(reader.read_u8()?);
    let data_len = reader.read_int::<u64>()?;

    let mut valid = id != 0
        && format
            .and_then(|format| image_len(width, height, format))
            .is_some_and(|expected| expected as u64 == data_len);

    let image = Image {
        id,
        number,
        width,
        height,
        format: format.unwrap_or(Format::Rgba),
        compression: Compression::None,
        data: Data::Pending(if valid { data_len as usize } else { 0 }),
        metadata: crate::terminal::kitty::graphics_image::Metadata {
            transient: flags.transient,
            implicit_id: flags.implicit_id,
            placement_count: 0,
        },
        ..Image::default()
    };

    if reader.read_u8()? == 0 {
        return Ok(DecodedImage {
            image,
            animation: None,
            valid,
        });
    }

    let state = match reader.read_u8()? {
        1 => State::Loading,
        2 => State::Running,
        _ => State::Stopped,
    };
    let max_loops = reader.read_int::<u32>()?;
    let current_loop = reader.read_int::<u32>()?;
    let current_index = reader.read_int::<u32>()?;
    let root_gap_ms = reader.read_int::<u32>()?;
    let frame_count = reader.read_int::<u32>()?;

    let mut animation = Animation {
        state,
        max_loops,
        current_loop,
        root_gap_ms,
        ..Animation::default()
    };
    let frame_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|value| value.checked_mul(4));
    for _ in 0..frame_count {
        let gap_ms = reader.read_int::<u32>()?;
        let len = reader.read_int::<u64>()?;
        if !valid {
            continue;
        }
        match frame_len {
            Some(expected) if expected != 0 && expected as u64 == len => {
                animation.frames.push(Frame {
                    data: Vec::new(),
                    gap_ms,
                    pending_len: expected,
                });
            }
            _ => valid = false,
        }
    }
    animation.current_index = if (current_index as usize) <= animation.frames.len() {
        current_index
    } else {
        0
    };

    Ok(DecodedImage {
        image,
        animation: Some(animation),
        valid,
    })
}

impl DecodedImage {
    fn restore(self, screen: &mut Screen) -> Result<()> {
        if !self.valid {
            return Ok(());
        }
        let frame_bytes = self
            .animation
            .as_ref()
            .map_or(0, |animation| animation.frame_bytes());
        {
            let storage = &screen.kitty_images;
            if self.image.data.len() + frame_bytes > storage.total_limit {
                return Ok(());
            }
        }

        let id = self.image.id;
        let pending = screen
            .kitty_images
            .add_pending_image(&mut screen.pages, self.image)
            .map_err(|_| Error::OutOfMemory)?;

        if let Some(animation) = self.animation {
            if frame_bytes > 0
                && screen
                    .kitty_images
                    .reserve_animation_bytes(&mut screen.pages, id, frame_bytes)
                    .is_err()
            {
                return Ok(());
            }
            if let Some(image) = screen.kitty_images.images.get_mut(&pending.id) {
                image.animation = Some(Box::new(animation));
            }
        }
        Ok(())
    }
}

struct DecodedPlacement {
    key: Option<PlacementKey>,
    location: DecodedLocation,
    placement: Placement,
}

enum DecodedLocation {
    Pin { page: u16, y: u16, x: u16 },
    Virtual,
    Relative(Relative),
    Invalid,
}

fn decode_placement_key(reader: &mut io::Reader<'_>) -> Result<Option<PlacementKey>> {
    let image_id = reader.read_int::<u32>()?;
    let tag = match reader.read_u8()? {
        0 => PlacementIdTag::Internal,
        1 => PlacementIdTag::External,
        _ => return Ok(None),
    };
    let id = reader.read_int::<u32>()?;
    if tag == PlacementIdTag::External && id == 0 {
        return Ok(None);
    }
    Ok(Some(PlacementKey {
        image_id,
        placement_id: PlacementId { tag, id },
    }))
}

fn decode_placement(reader: &mut io::Reader<'_>, in_page: bool) -> Result<DecodedPlacement> {
    let key = decode_placement_key(reader)?;
    let location = match reader.read_u8()? {
        0 => DecodedLocation::Pin {
            page: if in_page {
                0
            } else {
                reader.read_int::<u16>()?
            },
            y: reader.read_int::<u16>()?,
            x: reader.read_int::<u16>()?,
        },
        1 => {
            if in_page {
                DecodedLocation::Invalid
            } else {
                DecodedLocation::Virtual
            }
        }
        2 => {
            let parent = decode_placement_key(reader)?;
            let horizontal_offset = reader.read_int::<i32>()?;
            let vertical_offset = reader.read_int::<i32>()?;
            match parent {
                Some(parent) => DecodedLocation::Relative(Relative {
                    parent,
                    horizontal_offset,
                    vertical_offset,
                }),
                None => DecodedLocation::Invalid,
            }
        }
        _ => DecodedLocation::Invalid,
    };

    Ok(DecodedPlacement {
        key,
        location,
        placement: Placement {
            location: Location::Virtual,
            x_offset: reader.read_int::<u32>()?,
            y_offset: reader.read_int::<u32>()?,
            source_x: reader.read_int::<u32>()?,
            source_y: reader.read_int::<u32>()?,
            source_width: reader.read_int::<u32>()?,
            source_height: reader.read_int::<u32>()?,
            columns: reader.read_int::<u32>()?,
            rows: reader.read_int::<u32>()?,
            z: reader.read_int::<i32>()?,
        },
    })
}

impl DecodedPlacement {
    fn restore(
        self,
        screen: &mut Screen,
        nodes: Option<&[NodeId]>,
        page: Option<NodeId>,
        ready_generation: Option<u64>,
    ) -> Result<()> {
        let Some(key) = self.key else {
            return Ok(());
        };
        let Some(image) = screen.kitty_images.images.get(&key.image_id) else {
            return Ok(());
        };
        if ready_generation.is_some_and(|ready| image.transmission > ready) {
            return Ok(());
        }
        if screen.kitty_images.placements.contains_key(&key) {
            return Ok(());
        }

        let mut placement = self.placement;
        match self.location {
            DecodedLocation::Invalid => return Ok(()),
            DecodedLocation::Virtual => placement.location = Location::Virtual,
            DecodedLocation::Relative(rel) => {
                if !screen.kitty_images.placements.contains_key(&rel.parent) {
                    return Ok(());
                }
                placement.location = Location::Relative(rel);
            }
            DecodedLocation::Pin {
                page: pin_page,
                y,
                x,
            } => {
                let node = match (nodes, page) {
                    (Some(nodes), _) => match nodes.get(usize::from(pin_page)) {
                        Some(node) => *node,
                        None => return Ok(()),
                    },
                    (None, Some(node)) => node,
                    (None, None) => return Ok(()),
                };
                if usize::from(y) >= screen.pages.node_rows(node)
                    || usize::from(x) >= screen.pages.node_cols(node)
                {
                    return Ok(());
                }
                let pin = screen.pages.track_pin(Pin::at(node, x, y));
                placement.location = Location::Pin(pin);
            }
        }

        let Some(count) = screen
            .kitty_images
            .images
            .get(&key.image_id)
            .and_then(|image| image.metadata.placement_count.checked_add(1))
        else {
            placement.deinit(&mut screen.pages);
            return Ok(());
        };
        screen.kitty_images.placements.insert(key, placement);
        if let Some(image) = screen.kitty_images.images.get_mut(&key.image_id) {
            image.metadata.placement_count = count;
        }
        screen.kitty_images.mark_mutated();
        Ok(())
    }
}

fn decode_loading(
    reader: &mut io::Reader<'_>,
    payload_len: u32,
    screen: &mut Screen,
) -> Result<()> {
    let id = reader.read_int::<u32>()?;
    let number = reader.read_int::<u32>()?;
    let width = reader.read_int::<u32>()?;
    let height = reader.read_int::<u32>()?;
    let format = format_from_code(reader.read_u8()?);
    let compression = compression_from_code(reader.read_u8()?);
    let flags = ImageFlags::decode(reader.read_u8()?);
    let quiet = match reader.read_u8()? {
        0 => Some(Quiet::No),
        1 => Some(Quiet::Ok),
        2 => Some(Quiet::Failures),
        _ => None,
    };
    let response = Response {
        id: reader.read_int::<u32>()?,
        image_number: reader.read_int::<u32>()?,
        placement_id: reader.read_int::<u32>()?,
        frame: reader.read_int::<u32>()?,
        message: "",
    };

    let mut valid = format.is_some() && compression.is_some() && quiet.is_some();

    let display = if reader.read_u8()? == 0 {
        None
    } else {
        let mut display = Display {
            image_id: reader.read_int::<u32>()?,
            image_number: reader.read_int::<u32>()?,
            placement_id: reader.read_int::<u32>()?,
            x: reader.read_int::<u32>()?,
            y: reader.read_int::<u32>()?,
            width: reader.read_int::<u32>()?,
            height: reader.read_int::<u32>()?,
            x_offset: reader.read_int::<u32>()?,
            y_offset: reader.read_int::<u32>()?,
            columns: reader.read_int::<u32>()?,
            rows: reader.read_int::<u32>()?,
            ..Display::default()
        };
        display.cursor_movement = match reader.read_u8()? {
            0 => CursorMovement::After,
            1 => CursorMovement::None,
            _ => {
                valid = false;
                CursorMovement::After
            }
        };
        display.virtual_placement = reader.read_u8()? != 0;
        display.parent_id = reader.read_int::<u32>()?;
        display.parent_placement_id = reader.read_int::<u32>()?;
        display.horizontal_offset = reader.read_int::<i32>()?;
        display.vertical_offset = reader.read_int::<i32>()?;
        display.z = reader.read_int::<i32>()?;
        Some(display)
    };

    let frame = if reader.read_u8()? == 0 {
        None
    } else {
        let mut cmd = AnimationFrameLoading::default();
        let transmission = &mut cmd.transmission;
        transmission.format = match format_from_code(reader.read_u8()?) {
            Some(format) => format,
            None => {
                valid = false;
                Format::Rgba
            }
        };
        transmission.medium = match reader.read_u8()? {
            0 => Medium::Direct,
            1 => Medium::File,
            2 => Medium::TemporaryFile,
            3 => Medium::SharedMemory,
            _ => {
                valid = false;
                Medium::Direct
            }
        };
        transmission.width = reader.read_int::<u32>()?;
        transmission.height = reader.read_int::<u32>()?;
        transmission.size = reader.read_int::<u32>()?;
        transmission.offset = reader.read_int::<u32>()?;
        transmission.image_id = reader.read_int::<u32>()?;
        transmission.image_number = reader.read_int::<u32>()?;
        transmission.placement_id = reader.read_int::<u32>()?;
        transmission.compression = match compression_from_code(reader.read_u8()?) {
            Some(compression) => compression,
            None => {
                valid = false;
                Compression::None
            }
        };
        transmission.more_chunks = reader.read_u8()? != 0;
        transmission.usage = Usage::from_bits(reader.read_int::<u32>()?);
        cmd.x = reader.read_int::<u32>()?;
        cmd.y = reader.read_int::<u32>()?;
        cmd.create_frame = reader.read_int::<u32>()?;
        cmd.edit_frame = reader.read_int::<u32>()?;
        cmd.gap_ms = reader.read_int::<i32>()?;
        cmd.composition_mode = match reader.read_u8()? {
            0 => CompositionMode::AlphaBlend,
            1 => CompositionMode::Overwrite,
            _ => {
                valid = false;
                CompositionMode::AlphaBlend
            }
        };
        cmd.background = Background::from_bits(reader.read_int::<u32>()?);
        Some(cmd)
    };

    let data_len = reader.read_int::<u32>()?;
    if data_len > payload_len {
        return Err(Error::EndOfStream);
    }
    let data = reader.read_exact(data_len as usize)?.to_vec();

    if !valid || !screen.kitty_images.enabled() {
        return Ok(());
    }

    let mut loading = LoadingImage {
        image: Image {
            id,
            number,
            width,
            height,
            format: format.expect("validated format"),
            compression: compression.expect("validated compression"),
            metadata: crate::terminal::kitty::graphics_image::Metadata {
                transient: flags.transient,
                implicit_id: flags.implicit_id,
                placement_count: 0,
            },
            ..Image::default()
        },
        data: Vec::new(),
        display,
        frame: None,
        quiet: quiet.expect("validated quiet"),
        response,
        temporary_directory: None,
    };

    if let Some(cmd) = frame {
        let generation = screen
            .kitty_images
            .image_by_id_or_number(id, number)
            .map_or(0, |image| image.generation);
        loading.frame = Some(crate::terminal::kitty::graphics_image::FrameContext {
            cmd,
            image_generation: generation,
        });
    }

    loading.add_data(&data).map_err(|_| Error::OutOfMemory)?;
    screen.kitty_images.loading = Some(loading);
    Ok(())
}

/// What one KITTY_IMAGE_PAYLOAD record held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    pub key: ScreenKey,
    pub image_id: u32,
    pub frame: u32,
    pub bytes: usize,
}

/// Decode one KITTY_IMAGE_PAYLOAD record and attach its pixels.
///
/// `target` is the screen the record may complete an image on, together with
/// that screen's image-storage generation at READY. Pass `None` to consume and
/// validate the record while dropping its pixels.
pub fn decode_payload(
    reader: &mut record::Reader<'_>,
    record_header: record::Header,
    target: Option<(&mut Screen, u64)>,
) -> Result<Payload> {
    if record_header.tag != Tag::KITTY_IMAGE_PAYLOAD {
        return Err(Error::UnexpectedRecordTag);
    }
    let mut payload = io::Reader::new(reader.payload());
    let key = decode_key(&mut payload)?;
    let image_id = payload.read_int::<u32>()?;
    let frame = payload.read_int::<u32>()?;
    let decoded_len = payload.read_int::<u64>()?;

    let mut result = Payload {
        key,
        image_id,
        frame,
        bytes: 0,
    };

    let Some((screen, ready_generation)) = target else {
        return Ok(result);
    };
    let ticket: Option<PendingImage> = {
        let Some(image) = screen.kitty_images.images.get(&image_id) else {
            return Ok(result);
        };
        if image.transmission > ready_generation {
            return Ok(result);
        }
        let expected = match frame {
            0 => return Ok(result),
            1 => match image.data {
                Data::Pending(len) => len,
                Data::Complete(_) => return Ok(result),
            },
            _ => {
                let Some(animation) = &image.animation else {
                    return Ok(result);
                };
                let Some(pending) = animation.frames.get(frame as usize - 2) else {
                    return Ok(result);
                };
                if !pending.is_pending() {
                    return Ok(result);
                }
                pending.pending_len
            }
        };
        if expected as u64 != decoded_len {
            return Ok(result);
        }
        Some(PendingImage {
            id: image_id,
            transmission: image.transmission,
        })
    };

    let Some(ticket) = ticket else {
        return Ok(result);
    };

    let data = payload.read_exact(decoded_len as usize)?.to_vec();
    if !payload.is_empty() {
        return Err(Error::PayloadNotExhausted);
    }

    let attached = if frame == 1 {
        ticket.complete(&mut screen.kitty_images, data).is_ok()
    } else {
        ticket
            .complete_frame(&mut screen.kitty_images, frame, data)
            .is_ok()
    };
    if attached {
        result.bytes = decoded_len as usize;
    }
    Ok(result)
}

/// The history page a placements record restores onto.
pub struct PageTarget<'a> {
    pub screen: &'a mut Screen,
    pub page: NodeId,
    pub ready_generation: u64,
}

/// Decode one KITTY_IMAGE_PAGE_PLACEMENTS record.
pub fn decode_page_placements(
    reader: &mut record::Reader<'_>,
    record_header: record::Header,
    key: ScreenKey,
    target: Option<PageTarget<'_>>,
) -> Result<()> {
    if record_header.tag != Tag::KITTY_IMAGE_PAGE_PLACEMENTS {
        return Err(Error::UnexpectedRecordTag);
    }
    let mut payload = io::Reader::new(reader.payload());
    if decode_key(&mut payload)? != key {
        return Err(Error::UnexpectedKittyKey);
    }
    let count = payload.read_int::<u32>()?;
    let mut target = target;
    for _ in 0..count {
        let decoded = decode_placement(&mut payload, true)?;
        if let Some(target) = target.as_mut() {
            decoded.restore(
                target.screen,
                None,
                Some(target.page),
                Some(target.ready_generation),
            )?;
        }
    }
    if !payload.is_empty() {
        return Err(Error::PayloadNotExhausted);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::terminal::render::RenderState;
    use crate::terminal::snapshot::fixture;
    use crate::terminal::snapshot::{
        Continuation, DecodeOptions, Decoder, EncodeOptions, Progress, decode, encode, record,
    };
    use crate::terminal::terminal::Options as TerminalOptions;
    use crate::terminal::terminal::Terminal;

    fn test_terminal(cols: u16, rows: u16) -> Terminal {
        let mut terminal = Terminal::init(TerminalOptions {
            cols,
            rows,
            max_scrollback_bytes: None,
            max_scrollback_lines: None,
            ..TerminalOptions::default()
        })
        .unwrap();
        terminal.width_px = u32::from(cols) * 10;
        terminal.height_px = u32::from(rows) * 20;
        terminal
    }

    fn test_feed(terminal: &mut Terminal, bytes: &[u8]) {
        // SAFETY: `terminal` outlives the stream for this call.
        let mut stream = unsafe { terminal.vt_stream() };
        stream.next_slice(bytes);
    }

    fn base64(data: &[u8]) -> Vec<u8> {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        for chunk in data.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            out.push(ALPHABET[(b[0] >> 2) as usize]);
            out.push(ALPHABET[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize]);
            if chunk.len() > 1 {
                out.push(ALPHABET[(((b[1] & 0x0F) << 2) | (b[2] >> 6)) as usize]);
            } else {
                out.push(b'=');
            }
            if chunk.len() > 2 {
                out.push(ALPHABET[(b[2] & 0x3F) as usize]);
            } else {
                out.push(b'=');
            }
        }
        out
    }

    fn test_command(terminal: &mut Terminal, keys: &str, payload: &[u8]) {
        let encoded = base64(payload);
        let mut command = b"\x1b_G".to_vec();
        command.extend_from_slice(keys.as_bytes());
        if !payload.is_empty() {
            command.push(b';');
        }
        command.extend_from_slice(&encoded);
        command.extend_from_slice(b"\x1b\\");
        test_feed(terminal, &command);
    }

    fn test_pixels(len: usize, rgba: [u8; 4]) -> Vec<u8> {
        let mut result = Vec::with_capacity(len);
        for _ in 0..len / 4 {
            result.extend_from_slice(&rgba);
        }
        result
    }

    fn test_encode(terminal: &mut Terminal) -> Vec<u8> {
        let mut out = Vec::new();
        encode(
            &mut out,
            terminal,
            EncodeOptions {
                continuation: Continuation::Ground,
            },
        )
        .unwrap();
        out
    }

    fn test_decode(bytes: &[u8], options: DecodeOptions) -> Terminal {
        let mut decoded = decode(bytes, options).unwrap();
        decoded.to_owned()
    }

    fn test_decode_options() -> DecodeOptions {
        DecodeOptions {
            max_continuation_bytes: 1024,
            ..DecodeOptions::default()
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct TestRecord {
        start: usize,
        end: usize,
        tag: Tag,
    }

    fn test_records(bytes: &[u8]) -> Vec<TestRecord> {
        let mut result = Vec::new();
        let mut offset = crate::terminal::snapshot::envelope::ENCODED_LEN;
        while offset < bytes.len() {
            let tag = Tag(u16::from_le_bytes([bytes[offset], bytes[offset + 1]]));
            let len =
                u32::from_le_bytes(bytes[offset + 2..offset + 6].try_into().unwrap()) as usize;
            let end = offset + record::Header::LEN + len;
            result.push(TestRecord {
                start: offset,
                end,
                tag,
            });
            offset = end;
        }
        result
    }

    fn is_kitty_tag(tag: Tag) -> bool {
        matches!(
            tag,
            Tag::KITTY_IMAGE_STORAGE | Tag::KITTY_IMAGE_PAYLOAD | Tag::KITTY_IMAGE_PAGE_PLACEMENTS
        )
    }

    fn test_strip_kitty(bytes: &[u8]) -> Vec<u8> {
        let records = test_records(bytes);
        let mut result = Vec::new();
        result.extend_from_slice(&bytes[..records[0].start]);
        for record in records {
            if !is_kitty_tag(record.tag) {
                result.extend_from_slice(&bytes[record.start..record.end]);
            }
        }
        result
    }

    fn test_insert_unknown(bytes: &[u8]) -> Vec<u8> {
        let records = test_records(bytes);
        let mut result = Vec::new();
        result.extend_from_slice(&bytes[..records[0].start]);
        for (index, record) in records.iter().enumerate() {
            let payload = [index as u8; 8];
            record::test_write_raw(
                &mut result,
                0x4000 + index as u16,
                &payload[..index % payload.len()],
            )
            .unwrap();
            result.extend_from_slice(&bytes[record.start..record.end]);
        }
        result
    }

    fn expect_storage_equal(expected: &Terminal, actual: &Terminal, key: ScreenKey) {
        let expected_screen = expected.screens.get(key).unwrap();
        let actual_screen = actual.screens.get(key).unwrap();
        let expected_storage = &expected_screen.kitty_images;
        let actual_storage = &actual_screen.kitty_images;

        assert_eq!(expected_storage.next_image_id, actual_storage.next_image_id);
        assert_eq!(
            expected_storage.next_internal_placement_id,
            actual_storage.next_internal_placement_id
        );
        assert_eq!(expected_storage.total_bytes, actual_storage.total_bytes);
        assert_eq!(expected_storage.images.len(), actual_storage.images.len());
        for (id, image) in &expected_storage.images {
            let actual_image = actual_storage.images.get(id).unwrap();
            assert_eq!(image.number, actual_image.number);
            assert_eq!(image.width, actual_image.width);
            assert_eq!(image.height, actual_image.height);
            assert_eq!(image.format, actual_image.format);
            assert_eq!(image.metadata, actual_image.metadata);
            assert_eq!(image.data.len(), actual_image.data.len());
            assert_eq!(image.data.is_pending(), actual_image.data.is_pending());
            if let (Some(a), Some(b)) = (image.data.bytes(), actual_image.data.bytes()) {
                assert_eq!(a, b);
            }
            assert_eq!(image.animation.is_some(), actual_image.animation.is_some());
            if let (Some(a), Some(b)) = (&image.animation, &actual_image.animation) {
                assert_eq!(a.state, b.state);
                assert_eq!(a.max_loops, b.max_loops);
                assert_eq!(a.current_loop, b.current_loop);
                assert_eq!(a.current_index, b.current_index);
                assert_eq!(a.root_gap_ms, b.root_gap_ms);
                assert_eq!(a.frames.len(), b.frames.len());
                for (a, b) in a.frames.iter().zip(&b.frames) {
                    assert_eq!(a.gap_ms, b.gap_ms);
                    assert_eq!(a.pending_len, b.pending_len);
                    assert_eq!(a.data, b.data);
                }
            }
        }

        assert_eq!(
            expected_storage.placements.len(),
            actual_storage.placements.len()
        );
        for (key, placement) in &expected_storage.placements {
            let actual_placement = actual_storage.placements.get(key).unwrap();
            match (placement.location, actual_placement.location) {
                (Location::Pin(a), Location::Pin(b)) => {
                    let a = expected_screen
                        .pages
                        .point_from_pin(PointTag::Screen, expected_screen.pages.pin_get(a));
                    let b = actual_screen
                        .pages
                        .point_from_pin(PointTag::Screen, actual_screen.pages.pin_get(b));
                    assert_eq!(a, b);
                }
                (Location::Virtual, Location::Virtual) => {}
                (Location::Relative(a), Location::Relative(b)) => assert_eq!(a, b),
                _ => panic!("placement location kind differs"),
            }
            assert_eq!(placement.x_offset, actual_placement.x_offset);
            assert_eq!(placement.y_offset, actual_placement.y_offset);
            assert_eq!(placement.source_x, actual_placement.source_x);
            assert_eq!(placement.source_y, actual_placement.source_y);
            assert_eq!(placement.source_width, actual_placement.source_width);
            assert_eq!(placement.source_height, actual_placement.source_height);
            assert_eq!(placement.columns, actual_placement.columns);
            assert_eq!(placement.rows, actual_placement.rows);
            assert_eq!(placement.z, actual_placement.z);
        }

        assert_eq!(
            expected_storage.loading.is_some(),
            actual_storage.loading.is_some()
        );
        if let (Some(a), Some(b)) = (&expected_storage.loading, &actual_storage.loading) {
            assert_eq!(a.image.id, b.image.id);
            assert_eq!(a.image.number, b.image.number);
            assert_eq!(a.image.width, b.image.width);
            assert_eq!(a.image.height, b.image.height);
            assert_eq!(a.image.format, b.image.format);
            assert_eq!(a.image.compression, b.image.compression);
            assert_eq!(a.image.metadata, b.image.metadata);
            assert_eq!(a.display, b.display);
            assert_eq!(a.frame.is_some(), b.frame.is_some());
            if let (Some(a), Some(b)) = (a.frame, b.frame) {
                assert_eq!(a.cmd, b.cmd);
            }
            assert_eq!(a.quiet, b.quiet);
            assert_eq!(a.response.id, b.response.id);
            assert_eq!(a.response.image_number, b.response.image_number);
            assert_eq!(a.response.placement_id, b.response.placement_id);
            assert_eq!(a.response.frame, b.response.frame);
            assert_eq!(a.data, b.data);
        }
    }

    fn test_golden(terminal: &mut Terminal, name: &str, fixture_bytes: &[u8]) {
        let encoded = test_encode(terminal);
        fixture::expect_equal(name, fixture_bytes, &encoded);

        let restored = test_decode(fixture_bytes, test_decode_options());
        for key in [ScreenKey::Primary, ScreenKey::Alternate] {
            if terminal.screens.get(key).is_some() {
                expect_storage_equal(terminal, &restored, key);
            }
        }
        let mut restored = restored;
        assert_eq!(fixture_bytes, test_encode(&mut restored));
    }

    fn test_placed_terminal() -> Terminal {
        let mut terminal = test_terminal(4, 2);
        let pixels = test_pixels(256, [255, 0, 0, 255]);
        test_command(
            &mut terminal,
            "a=T,f=32,s=8,v=8,i=1,c=2,r=1,C=1,q=2",
            &pixels,
        );
        assert_eq!(1, terminal.screens.active().kitty_images.placements.len());
        terminal
    }

    #[test]
    fn golden_snapshot_with_one_placed_rgba_image() {
        let mut terminal = test_placed_terminal();
        let reference = fixture::parse(include_str!("testdata/kitty-placed-v1.hex"));
        test_golden(&mut terminal, "kitty-placed-v1.hex", &reference);
    }

    #[test]
    fn golden_snapshot_with_a_source_rectangle_and_offsets() {
        let mut terminal = test_terminal(4, 2);
        let pixels = test_pixels(64, [0, 255, 0, 255]);
        test_command(
            &mut terminal,
            "a=T,f=32,s=4,v=4,i=2,p=7,x=1,y=1,w=2,h=2,X=3,Y=4,z=-5,C=1,q=2",
            &pixels,
        );
        let reference = fixture::parse(include_str!("testdata/kitty-source-rect-v1.hex"));
        test_golden(&mut terminal, "kitty-source-rect-v1.hex", &reference);
    }

    fn test_virtual_terminal() -> Terminal {
        let mut terminal = test_terminal(4, 2);
        let pixels = test_pixels(16, [0, 0, 255, 255]);
        test_command(
            &mut terminal,
            "a=T,U=1,f=32,s=2,v=2,i=3,c=2,r=1,q=2",
            &pixels,
        );
        terminal
            .set_attribute(crate::terminal::sgr::Attribute::Fg256(3))
            .unwrap();
        terminal
            .print_string("\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{0305}\u{030D}".as_bytes())
            .unwrap();
        terminal
    }

    #[test]
    fn golden_snapshot_with_a_virtual_placement() {
        let mut terminal = test_virtual_terminal();
        let reference = fixture::parse(include_str!("testdata/kitty-virtual-v1.hex"));
        test_golden(&mut terminal, "kitty-virtual-v1.hex", &reference);
    }

    #[test]
    fn golden_snapshot_with_a_relative_chain_rooted_at_a_pinned_placement() {
        let mut terminal = test_terminal(4, 3);
        let pixels = test_pixels(4, [1, 2, 3, 4]);
        test_command(&mut terminal, "a=t,f=32,s=1,v=1,i=1,q=2", &pixels);
        test_command(&mut terminal, "a=t,f=32,s=1,v=1,i=2,q=2", &pixels);
        test_command(&mut terminal, "a=p,i=1,C=1,q=2", b"");
        test_command(&mut terminal, "a=p,i=2,p=5,P=1,H=1,V=1,q=2", b"");
        test_command(&mut terminal, "a=p,i=1,p=6,P=2,Q=5,H=-1,V=1,q=2", b"");
        assert_eq!(3, terminal.screens.active().kitty_images.placements.len());
        let reference = fixture::parse(include_str!("testdata/kitty-relative-v1.hex"));
        test_golden(&mut terminal, "kitty-relative-v1.hex", &reference);
    }

    fn test_history_terminal_screen() -> Terminal {
        let mut terminal = test_terminal(2, 2);
        let mut builder =
            crate::terminal::pagelist::Builder::init(crate::terminal::pagelist::Options {
                cols: 2,
                rows: 2,
                max_size: None,
                max_lines: None,
            })
            .unwrap();
        for cp in ['A', 'B', 'C'] {
            let node = builder
                .allocate_page(crate::terminal::page::Capacity {
                    cols: 2,
                    rows: 2,
                    ..Default::default()
                })
                .unwrap();
            let page = builder.page(node);
            page.size.cols = 2;
            page.size.rows = 2;
            unsafe {
                (*page.get_row_and_cell(0, 0).cell).set_codepoint(u32::from(cp));
            }
        }
        let mut pages = builder.finish().unwrap();
        let top = pages.get_top_left(PointTag::Active);
        let pin = pages.track_pin(Pin::at(top.node, top.x, top.y));
        let mut cursor = crate::terminal::screen::Cursor::new(pin);
        cursor.x = top.x;
        cursor.y = top.y;
        let replacement = Screen {
            history_revision: 0,
            pages,
            no_scrollback: false,
            cursor,
            saved_cursor: None,
            selection: None,
            charset: Default::default(),
            protected_mode: crate::terminal::ansi::ProtectedMode::Off,
            kitty_keyboard: Default::default(),
            kitty_images: ImageStorage::default(),
            semantic_prompt: crate::terminal::screen::SemanticPrompt::DISABLED,
            dirty: Default::default(),
        };
        let primary = terminal.screens.get_mut(ScreenKey::Primary).unwrap();
        let old = std::mem::replace(primary, replacement);
        old.deinit();
        terminal
    }

    fn test_place(
        terminal: &mut Terminal,
        node: NodeId,
        image_id: u32,
        placement_id: u32,
        y: u16,
        x: u16,
    ) {
        let screen = terminal.screens.active_mut();
        let pin = screen.pages.track_pin(Pin::at(node, x, y));
        screen
            .kitty_images
            .add_placement(
                &mut screen.pages,
                image_id,
                placement_id,
                Placement {
                    location: Location::Pin(pin),
                    columns: 1,
                    rows: 1,
                    ..Placement::default()
                },
            )
            .unwrap();
    }

    fn test_history_placed_terminal() -> Terminal {
        let mut terminal = test_history_terminal_screen();
        let pixels = test_pixels(4, [9, 9, 9, 255]);
        test_command(&mut terminal, "a=t,f=32,s=1,v=1,i=4,q=2", &pixels);
        let oldest = terminal.screens.active().pages.first().unwrap();
        let newest_history = terminal.screens.active().pages.node(oldest).next().unwrap();
        let active = terminal
            .screens
            .active()
            .pages
            .node(newest_history)
            .next()
            .unwrap();
        test_place(&mut terminal, oldest, 4, 1, 1, 1);
        test_place(&mut terminal, newest_history, 4, 2, 0, 0);
        test_place(&mut terminal, active, 4, 3, 1, 0);
        test_command(&mut terminal, "a=p,i=4,p=9,P=4,Q=1,H=1,q=2", b"");
        assert_eq!(4, terminal.screens.active().kitty_images.placements.len());
        terminal
    }

    #[test]
    fn golden_snapshot_with_placements_in_history() {
        let mut terminal = test_history_placed_terminal();
        let reference = fixture::parse(include_str!("testdata/kitty-history-v1.hex"));
        test_golden(&mut terminal, "kitty-history-v1.hex", &reference);
    }

    fn test_animation_terminal() -> Terminal {
        let mut terminal = test_terminal(4, 2);
        test_command(
            &mut terminal,
            "a=T,f=32,s=2,v=1,i=5,C=1,q=2",
            &test_pixels(8, [255, 0, 0, 255]),
        );
        test_command(
            &mut terminal,
            "a=f,i=5,f=32,s=2,v=1,z=50,q=2",
            &test_pixels(8, [0, 255, 0, 255]),
        );
        test_command(
            &mut terminal,
            "a=f,i=5,f=32,s=1,v=1,z=70,q=2",
            &test_pixels(4, [0, 0, 255, 255]),
        );
        test_command(&mut terminal, "a=a,i=5,r=1,z=30,q=2", b"");
        test_command(&mut terminal, "a=a,i=5,c=2,q=2", b"");
        test_command(&mut terminal, "a=a,i=5,s=3,v=3,q=2", b"");
        let animation = terminal
            .screens
            .active()
            .kitty_images
            .image_by_id(5)
            .unwrap()
            .animation
            .as_ref()
            .unwrap();
        assert_eq!(State::Running, animation.state);
        assert_eq!(3, animation.frame_count());
        assert_eq!(1, animation.current_index);
        terminal
    }

    #[test]
    fn golden_snapshot_with_a_running_three_frame_animation() {
        let mut terminal = test_animation_terminal();
        let reference = fixture::parse(include_str!("testdata/kitty-animation-v1.hex"));
        test_golden(&mut terminal, "kitty-animation-v1.hex", &reference);
    }

    const LOADING_PIXELS: [u8; 16] = [7, 7, 7, 255, 7, 7, 7, 255, 7, 7, 7, 255, 7, 7, 7, 255];
    const LOADING_CUT: usize = 6;

    #[test]
    fn golden_snapshot_with_an_in_progress_chunked_load() {
        let mut terminal = test_terminal(4, 2);
        test_command(
            &mut terminal,
            "a=T,f=32,s=2,v=2,i=6,c=1,r=1,q=2,m=1",
            &LOADING_PIXELS[..LOADING_CUT],
        );
        assert!(terminal.screens.active().kitty_images.loading.is_some());
        let reference = fixture::parse(include_str!("testdata/kitty-loading-v1.hex"));
        test_golden(&mut terminal, "kitty-loading-v1.hex", &reference);
    }

    #[test]
    fn golden_snapshot_with_an_image_on_the_alternate_screen() {
        let mut terminal = test_terminal(4, 2);
        test_command(
            &mut terminal,
            "a=T,f=32,s=1,v=1,i=1,C=1,q=2",
            &test_pixels(4, [1, 1, 1, 255]),
        );
        terminal.switch_screen(ScreenKey::Alternate);
        test_command(&mut terminal, "a=T,f=24,s=1,v=1,i=1,C=1,q=2", &[2, 2, 2]);
        let reference = fixture::parse(include_str!("testdata/kitty-alternate-v1.hex"));
        test_golden(&mut terminal, "kitty-alternate-v1.hex", &reference);
    }

    #[test]
    fn a_terminal_without_images_encodes_no_kitty_graphics_records() {
        let mut terminal = test_terminal(4, 2);
        let before = test_encode(&mut terminal);
        for record in test_records(&before) {
            assert!(!is_kitty_tag(record.tag));
        }

        test_command(
            &mut terminal,
            "a=t,f=32,s=1,v=1,i=1,q=2",
            &test_pixels(4, [1, 2, 3, 4]),
        );
        test_command(
            &mut terminal,
            "a=t,f=32,s=1,v=1,I=4,q=2",
            &test_pixels(4, [1, 2, 3, 4]),
        );
        test_command(&mut terminal, "a=p,i=1,C=1,q=2", b"");
        test_feed(
            &mut terminal,
            b"\x1b_Ga=d,d=I,i=1,q=2\x1b\\\x1b_Ga=d,d=N,I=4,q=2\x1b\\",
        );
        assert!(terminal.screens.active().kitty_images.images.is_empty());
        assert_ne!(
            0,
            terminal
                .screens
                .active()
                .kitty_images
                .next_internal_placement_id
        );
        let after = test_encode(&mut terminal);
        assert_eq!(before, after);
    }

    #[test]
    fn kitty_graphics_records_are_skipped_without_kitty_graphics_support() {
        let fixtures: Vec<Vec<u8>> = vec![
            fixture::parse(include_str!("testdata/kitty-placed-v1.hex")),
            fixture::parse(include_str!("testdata/kitty-source-rect-v1.hex")),
            fixture::parse(include_str!("testdata/kitty-virtual-v1.hex")),
            fixture::parse(include_str!("testdata/kitty-relative-v1.hex")),
            fixture::parse(include_str!("testdata/kitty-history-v1.hex")),
            fixture::parse(include_str!("testdata/kitty-animation-v1.hex")),
            fixture::parse(include_str!("testdata/kitty-loading-v1.hex")),
            fixture::parse(include_str!("testdata/kitty-alternate-v1.hex")),
        ];
        for fixture_bytes in fixtures {
            let stripped = test_strip_kitty(&fixture_bytes);
            assert!(stripped.len() < fixture_bytes.len());
            let mut restored = test_decode(&stripped, test_decode_options());
            assert_eq!(stripped, test_encode(&mut restored));
        }
    }

    #[test]
    fn golden_snapshot_with_an_unknown_record_in_every_position() {
        let history = fixture::parse(include_str!("testdata/kitty-history-v1.hex"));
        let expected = test_insert_unknown(&history);
        let reference = fixture::parse(include_str!("testdata/unknown-records-v1.hex"));
        fixture::expect_equal("unknown-records-v1.hex", &reference, &expected);

        let mut restored = test_decode(&reference, test_decode_options());
        assert_eq!(history, test_encode(&mut restored));

        let mut decoder = Decoder::init(&reference);
        let mut decoded = decoder.ready(test_decode_options()).unwrap();
        let mut incremental = decoded.to_owned();
        while decoder.next(&mut incremental).unwrap().is_some() {}
        assert_eq!(history, test_encode(&mut incremental));

        let records = test_records(&reference);
        for record in records {
            if !record.tag.known() {
                continue;
            }
            let mut corrupted = reference.clone();
            corrupted[record.start] ^= 1;
            assert_eq!(
                Err(Error::InvalidChecksum),
                decode(&corrupted, test_decode_options()).map(|_| ())
            );
        }
    }

    #[test]
    fn decode_with_a_smaller_limit_keeps_the_newest_images() {
        let mut terminal = test_terminal(4, 3);
        let pixels = test_pixels(64, [5, 5, 5, 255]);
        test_command(&mut terminal, "a=T,f=32,s=4,v=4,i=1,p=1,C=1,q=2", &pixels);
        test_command(&mut terminal, "a=T,f=32,s=4,v=4,i=2,p=1,C=1,q=2", &pixels);
        test_command(&mut terminal, "a=T,f=32,s=4,v=4,i=3,p=1,C=1,q=2", &pixels);
        test_command(&mut terminal, "a=p,i=3,p=2,P=1,Q=1,H=1,q=2", b"");
        assert_eq!(4, terminal.screens.active().kitty_images.placements.len());
        let encoded = test_encode(&mut terminal);

        let restored = test_decode(
            &encoded,
            DecodeOptions {
                max_continuation_bytes: 0,
                kitty_image_storage_limit: Some(150),
                ..DecodeOptions::default()
            },
        );
        let storage = &restored.screens.active().kitty_images;
        assert_eq!(150, storage.total_limit);
        assert_eq!(2, storage.images.len());
        assert!(storage.image_by_id(1).is_none());
        assert_eq!(
            &pixels[..],
            storage.image_by_id(2).unwrap().data.bytes().unwrap()
        );
        assert_eq!(
            &pixels[..],
            storage.image_by_id(3).unwrap().data.bytes().unwrap()
        );
        assert_eq!(2, storage.placements.len());
        for key in storage.placements.keys() {
            assert_ne!(1, key.image_id);
        }
        assert_eq!(128, storage.total_bytes);

        let empty = test_decode(
            &encoded,
            DecodeOptions {
                max_continuation_bytes: 0,
                kitty_image_storage_limit: Some(10),
                ..DecodeOptions::default()
            },
        );
        assert!(empty.screens.active().kitty_images.images.is_empty());
        assert_eq!(0, empty.screens.active().kitty_images.total_bytes);
    }

    #[test]
    fn incremental_decode_restores_images_at_ready_and_payloads_after() {
        let mut terminal = test_animation_terminal();
        test_command(
            &mut terminal,
            "a=T,f=32,s=8,v=8,i=9,C=1,q=2",
            &test_pixels(256, [3, 3, 3, 255]),
        );
        let encoded = test_encode(&mut terminal);

        let mut decoder = Decoder::init(&encoded);
        let mut decoded = decoder.ready(test_decode_options()).unwrap();
        let mut restored = decoded.to_owned();

        let counts = decoded.kitty(ScreenKey::Primary);
        assert_eq!(2, counts.images);
        assert_eq!(256 + 3 * 8, counts.pending_bytes);
        assert_eq!(0, decoded.kitty(ScreenKey::Alternate).images);
        let storage = &restored.screens.active().kitty_images;
        assert_eq!(
            terminal.screens.active().kitty_images.total_bytes,
            storage.total_bytes
        );
        assert!(storage.image_by_id(5).unwrap().data.is_pending());
        assert_eq!(2, storage.placements.len());

        let expected = [(5u32, 2u32, 8usize), (9, 1, 256), (5, 1, 8), (5, 3, 8)];
        for (index, (id, frame, bytes)) in expected.into_iter().enumerate() {
            let progress = decoder.next(&mut restored).unwrap().unwrap();
            assert_eq!(
                Progress::Image {
                    key: ScreenKey::Primary,
                    image_id: id,
                    frame,
                    bytes,
                },
                progress
            );
            let playing = restored
                .screens
                .active_mut()
                .kitty_images
                .animation_tick(1000)
                .is_some();
            assert_eq!(index == expected.len() - 1, playing);
        }
        assert!(decoder.next(&mut restored).unwrap().is_none());
        expect_storage_equal(&terminal, &restored, ScreenKey::Primary);
    }

    #[test]
    fn a_payload_for_an_image_replaced_after_ready_is_dropped() {
        let mut terminal = test_placed_terminal();
        let encoded = test_encode(&mut terminal);
        let mut decoder = Decoder::init(&encoded);
        let mut decoded = decoder.ready(test_decode_options()).unwrap();
        let mut restored = decoded.to_owned();

        let live = test_pixels(4, [0, 0, 0, 255]);
        test_command(&mut restored, "a=t,f=32,s=1,v=1,i=1,q=2", &live);
        let progress = decoder.next(&mut restored).unwrap().unwrap();
        assert_eq!(
            Progress::Image {
                key: ScreenKey::Primary,
                image_id: 1,
                frame: 1,
                bytes: 0
            },
            progress
        );
        assert!(decoder.next(&mut restored).unwrap().is_none());
        let storage = &restored.screens.active().kitty_images;
        assert_eq!(
            &live[..],
            storage.image_by_id(1).unwrap().data.bytes().unwrap()
        );
        assert_eq!(4, storage.total_bytes);
    }

    #[test]
    fn a_dropped_history_page_drops_its_placements() {
        let mut terminal = test_history_placed_terminal();
        let encoded = test_encode(&mut terminal);

        {
            let mut decoder = Decoder::init(&encoded);
            let mut decoded = decoder.ready(test_decode_options()).unwrap();
            let restored = decoded.terminal.as_mut().unwrap();
            let storage = &restored.screens.active().kitty_images;
            assert_eq!(1, storage.placements.len());
            let _ = decoder.next(restored).unwrap().unwrap();
            let newest = decoder.next(restored).unwrap().unwrap();
            assert!(matches!(newest, Progress::Page { rows: 2, .. }));
            assert_eq!(2, restored.screens.active().kitty_images.placements.len());
            let oldest = decoder.next(restored).unwrap().unwrap();
            assert!(matches!(oldest, Progress::Page { rows: 2, .. }));
            assert_eq!(4, restored.screens.active().kitty_images.placements.len());
            assert!(decoder.next(restored).unwrap().is_none());
            expect_storage_equal(&terminal, restored, ScreenKey::Primary);
        }

        {
            let mut decoder = Decoder::init(&encoded);
            let mut decoded = decoder.ready(test_decode_options()).unwrap();
            let mut restored = decoded.to_owned();
            restored
                .resize(crate::terminal::terminal::Resize {
                    cols: 3,
                    rows: 2,
                    cell_size_px: None,
                })
                .unwrap();
            let mut pages = 0;
            while let Some(progress) = decoder.next(&mut restored).unwrap() {
                if let Progress::Page { rows, .. } = progress {
                    assert_eq!(0, rows);
                    pages += 1;
                }
            }
            assert_eq!(2, pages);
            let storage = &restored.screens.active().kitty_images;
            for key in storage.placements.keys() {
                assert_eq!(PlacementIdTag::External, key.placement_id.tag);
                assert_eq!(3, key.placement_id.id);
            }
        }
    }

    #[test]
    fn an_image_placed_only_in_history_arrives_with_its_page() {
        let mut terminal = test_history_terminal_screen();
        test_command(
            &mut terminal,
            "a=t,f=32,s=1,v=1,i=4,q=2",
            &test_pixels(4, [9, 9, 9, 255]),
        );
        test_command(
            &mut terminal,
            "a=t,f=32,s=1,v=1,i=5,q=2",
            &test_pixels(4, [7, 7, 7, 255]),
        );
        let oldest = terminal.screens.active().pages.first().unwrap();
        test_place(&mut terminal, oldest, 4, 1, 1, 1);
        let encoded = test_encode(&mut terminal);

        let records = test_records(&encoded);
        let mut tags = Vec::new();
        let mut after_ready = false;
        for record in records {
            if after_ready {
                tags.push(record.tag);
            }
            if record.tag == Tag::READY {
                after_ready = true;
            }
        }
        assert_eq!(
            vec![
                Tag::HISTORY,
                Tag::PAGE,
                Tag::PAGE,
                Tag::KITTY_IMAGE_PAGE_PLACEMENTS,
                Tag::KITTY_IMAGE_PAYLOAD,
                Tag::KITTY_IMAGE_PAYLOAD,
                Tag::FINISH,
            ],
            tags
        );

        let mut decoder = Decoder::init(&encoded);
        let mut decoded = decoder.ready(test_decode_options()).unwrap();
        let restored = decoded.terminal.as_mut().unwrap();
        assert_eq!(0, restored.screens.active().kitty_images.placements.len());
        for _ in 0..2 {
            assert!(matches!(
                decoder.next(restored).unwrap().unwrap(),
                Progress::Page { .. }
            ));
        }
        assert_eq!(1, restored.screens.active().kitty_images.placements.len());
        assert!(
            restored
                .screens
                .active()
                .kitty_images
                .image_by_id(4)
                .unwrap()
                .data
                .is_pending()
        );
        let first = decoder.next(restored).unwrap().unwrap();
        assert_eq!(
            Progress::Image {
                key: ScreenKey::Primary,
                image_id: 4,
                frame: 1,
                bytes: 4
            },
            first
        );
        let second = decoder.next(restored).unwrap().unwrap();
        assert_eq!(
            Progress::Image {
                key: ScreenKey::Primary,
                image_id: 5,
                frame: 1,
                bytes: 4
            },
            second
        );
        assert!(decoder.next(restored).unwrap().is_none());
        expect_storage_equal(&terminal, restored, ScreenKey::Primary);
    }

    #[test]
    fn history_placements_restore_onto_compressed_history_pages() {
        let mut terminal = test_history_placed_terminal();
        let encoded = test_encode(&mut terminal);
        let restored = test_decode(
            &encoded,
            DecodeOptions {
                max_continuation_bytes: 1024,
                compress_history: true,
                ..DecodeOptions::default()
            },
        );
        expect_storage_equal(&terminal, &restored, ScreenKey::Primary);
        assert_eq!(4, restored.screens.active().kitty_images.placements.len());
    }

    #[test]
    fn a_restored_in_progress_load_continues_the_chunked_transmission() {
        let mut terminal = test_terminal(4, 2);
        test_command(
            &mut terminal,
            "a=T,f=32,s=2,v=2,i=6,c=1,r=1,q=2,m=1",
            &LOADING_PIXELS[..LOADING_CUT],
        );
        let reference = fixture::parse(include_str!("testdata/kitty-loading-v1.hex"));
        let mut restored = test_decode(&reference, test_decode_options());

        for target in [&mut terminal, &mut restored] {
            test_command(target, "m=0", &LOADING_PIXELS[LOADING_CUT..]);
            let storage = &target.screens.active().kitty_images;
            assert!(storage.loading.is_none());
            assert_eq!(
                &LOADING_PIXELS[..],
                storage.image_by_id(6).unwrap().data.bytes().unwrap()
            );
            assert_eq!(1, storage.placements.len());
        }
        expect_storage_equal(&terminal, &restored, ScreenKey::Primary);
    }

    #[test]
    fn a_payload_with_fewer_pixels_than_it_declares_fails() {
        let reference = fixture::parse(include_str!("testdata/kitty-placed-v1.hex"));
        let records = test_records(&reference);
        let payload = records
            .iter()
            .find(|record| record.tag == Tag::KITTY_IMAGE_PAYLOAD)
            .unwrap();
        let mut short = Vec::new();
        short.extend_from_slice(&reference[..payload.start]);
        let body = &reference[payload.start + record::Header::LEN..payload.end - 1];
        record::test_write_raw(&mut short, Tag::KITTY_IMAGE_PAYLOAD.value(), body).unwrap();
        short.extend_from_slice(&reference[payload.end..]);
        assert_eq!(
            Err(Error::EndOfStream),
            decode(&short, test_decode_options()).map(|_| ())
        );
    }

    #[test]
    fn completing_a_placeholder_images_payload_updates_the_render_state() {
        let mut terminal = test_virtual_terminal();
        let encoded = test_encode(&mut terminal);
        let mut decoder = Decoder::init(&encoded);
        let mut decoded = decoder.ready(test_decode_options()).unwrap();
        let mut restored = decoded.to_owned();
        let mut state = RenderState::default();

        state.update(&mut restored);
        let mut iterator = state.image_placement_iterator();
        assert!(iterator.next().is_none());

        let progress = decoder.next(&mut restored).unwrap().unwrap();
        assert_eq!(
            Progress::Image {
                key: ScreenKey::Primary,
                image_id: 3,
                frame: 1,
                bytes: 16
            },
            progress
        );
        state.update(&mut restored);
        let mut iterator = state.image_placement_iterator();
        let placement = iterator.next().unwrap();
        assert_eq!(3, placement.image_id);
        assert_eq!(2, placement.cols);
        assert!(iterator.next().is_none());
    }

    fn test_move_payload(bytes: &[u8], position: usize) -> Vec<u8> {
        let records = test_records(bytes);
        let payload = records
            .iter()
            .find(|record| record.tag == Tag::KITTY_IMAGE_PAYLOAD)
            .unwrap();
        let payload_start = payload.start;
        let payload_end = payload.end;
        let mut result = Vec::new();
        result.extend_from_slice(&bytes[..records[0].start]);
        let mut index = 0;
        for record in records {
            if record.tag == Tag::KITTY_IMAGE_PAYLOAD {
                continue;
            }
            if index == position {
                result.extend_from_slice(&bytes[payload_start..payload_end]);
            }
            result.extend_from_slice(&bytes[record.start..record.end]);
            index += 1;
        }
        result
    }

    #[test]
    fn a_payload_may_come_anywhere_after_ready() {
        let mut terminal = test_history_placed_terminal();
        let encoded = test_encode(&mut terminal);
        let mut others = Vec::new();
        for record in test_records(&encoded) {
            if record.tag != Tag::KITTY_IMAGE_PAYLOAD {
                others.push(record.tag);
            }
        }
        let ready = others.iter().position(|tag| *tag == Tag::READY).unwrap();
        let finish = others.len() - 1;
        assert_eq!(Tag::FINISH, others[finish]);

        for (position, tag) in others.iter().enumerate().take(finish + 1).skip(ready + 1) {
            let moved = test_move_payload(&encoded, position);
            if *tag == Tag::KITTY_IMAGE_PAGE_PLACEMENTS {
                assert_eq!(
                    Err(Error::UnexpectedRecordTag),
                    decode(&moved, test_decode_options()).map(|_| ())
                );
                continue;
            }
            let restored = test_decode(&moved, test_decode_options());
            expect_storage_equal(&terminal, &restored, ScreenKey::Primary);
        }

        let index = (ready + 1..others.len())
            .find(|&i| others[i] == Tag::PAGE && others[i - 1] == Tag::KITTY_IMAGE_PAGE_PLACEMENTS)
            .unwrap();
        let expected = test_move_payload(&encoded, index);
        let reference = fixture::parse(include_str!("testdata/kitty-payload-in-history-v1.hex"));
        fixture::expect_equal("kitty-payload-in-history-v1.hex", &reference, &expected);
    }

    #[test]
    fn kitty_image_storage_must_belong_to_the_screen_before_it() {
        let mut terminal = test_placed_terminal();
        let mut encoded = Vec::new();
        crate::terminal::snapshot::envelope::encode(&mut encoded);
        let mut stream = record::Writer::new(&mut encoded);
        crate::terminal::snapshot::terminal::encode(&terminal, &mut stream).unwrap();
        {
            let primary = terminal.screens.get_mut(ScreenKey::Primary).unwrap();
            crate::terminal::snapshot::screen::encode(primary, ScreenKey::Primary, &mut stream)
                .unwrap();
            let plan = Plan::init(primary, ScreenKey::Alternate).unwrap();
            plan.encode_storage(&mut stream).unwrap();
        }
        crate::terminal::snapshot::continuation::encode(&Continuation::Ground, &mut stream)
            .unwrap();
        drop(stream);

        assert_eq!(
            Err(Error::UnexpectedKittyKey),
            decode(&encoded, test_decode_options()).map(|_| ())
        );
    }

    #[test]
    fn history_placements_skip_an_image_replaced_after_ready() {
        let mut terminal = test_history_placed_terminal();
        let encoded = test_encode(&mut terminal);
        let mut decoder = Decoder::init(&encoded);
        let mut decoded = decoder.ready(test_decode_options()).unwrap();
        let mut restored = decoded.to_owned();

        let live = test_pixels(4, [0, 0, 0, 255]);
        test_command(&mut restored, "a=t,f=32,s=1,v=1,i=4,q=2", &live);
        while decoder.next(&mut restored).unwrap().is_some() {}
        let storage = &restored.screens.active().kitty_images;
        assert_eq!(
            &live[..],
            storage.image_by_id(4).unwrap().data.bytes().unwrap()
        );
        assert_eq!(0, storage.placements.len());
    }
}
