//! Kitty graphics command execution.
//!
//! This is a port of `src/terminal/kitty/graphics_exec.zig`. It dispatches
//! parsed [`Command`]s to the query, display, delete, transmit, and animation
//! handlers, and owns the response/quiet handling that wraps every action.
//!
//! # Divergences from Ghostty
//!
//! - `Terminal` is not ported. [`execute`] instead takes the active
//!   [`Screen`], the pixel [`CellMetrics`], and the [`ScrollRegion`] the caller
//!   wants cursor movement to respect. Screen switching is not implemented;
//!   the supplied screen is always the active one.
//! - There is no allocator parameter. Rust values own their memory, so the
//!   out-of-memory paths that Ghostty can reach through an allocator are
//!   limited to the explicit fallible allocations preserved below
//!   (`LoadingImage`, animation canvases, and animation frame vectors).
//! - [`LoadingImage`] is stored inline in [`ImageStorage::loading`] rather than
//!   behind an allocated pointer. Chunk continuation moves the value out of
//!   storage, mutates it, and moves it back, which keeps the same observable
//!   state transitions.
//! - Upstream copies a completed [`Image`] out of storage and keeps using it.
//!   Here the image is moved into storage, and only the identifiers and
//!   metadata needed for responses are retained.
//! - Cursor movement uses [`Screen::cursor_down`] and
//!   [`Screen::cursor_down_scroll`] because `Screen::cursor_down_or_scroll` is
//!   private. The result is the same full-screen subset Ghostty uses when no
//!   screen switching is involved.
//! - Animation frame composition uses owned temporary buffers or
//!   [`std::mem::take`] to avoid aliasing a frame with itself; Ghostty uses a
//!   const-cast. Both rely on the same validated, non-overlapping rectangles.

use super::graphics_animation::{Animation, DEFAULT_GAP_MS, Frame, State};
use super::graphics_command::{
    AnimationAction, AnimationControl, AnimationFrameComposition, Command, Control, CursorMovement,
    DeleteAction, Display, Format, Medium, Quiet, Response,
};
use super::graphics_image::{Data, Error as ImageError, Image, LoadingImage};
use super::graphics_pixel::{compose_canvas_rect, compose_rect, fill_background, rgba_from_format};
use super::graphics_storage::{
    CellMetrics, ImageIdMode, ImageStorage, Location, ParentError, Placement, PlacementId,
    PlacementKey, Relative, ScrollRegion, StorageError,
};
use crate::terminal::pagelist::PageList;
use crate::terminal::point::{Coordinate, Point};
use crate::terminal::screen::Screen;

/// Execute a Kitty graphics command against the given screen.
///
/// The command never fails: the returned response may report an error, or
/// `None` when the command's quiet setting suppresses a response. The caller
/// is responsible for encoding and writing any returned [`Response`].
///
/// `metrics` supplies the pixel geometry placement math needs and
/// `scroll_region` is the region cursor movement should scroll at its bottom.
pub fn execute(
    screen: &mut Screen,
    metrics: &CellMetrics,
    scroll_region: ScrollRegion,
    cmd: &Command,
) -> Option<Response> {
    // If storage is disabled then we disable the full protocol. This means
    // we don't even respond to queries so the terminal completely acts as
    // if this feature is not supported.
    if !screen.kitty_images.enabled() {
        return None;
    }

    // The quiet settings used to control the response. We have to make this
    // a mutable value because in certain special cases (namely chunked
    // transmissions) this can change.
    let mut quiet = cmd.quiet;

    // The protocol makes i and I mutually exclusive for every action, so this
    // must happen before dispatch and before an action can mutate storage.
    // https://sw.kovidgoyal.net/kitty/graphics-protocol/#requesting-image-ids-from-the-terminal
    let identifiers = cmd.control.identifiers();
    if identifiers.image_id > 0 && identifiers.image_number > 0 {
        let resp = Response {
            id: identifiers.image_id,
            image_number: identifiers.image_number,
            placement_id: identifiers.placement_id,
            message: "EINVAL: image ID and number are mutually exclusive",
            ..Response::default()
        };

        return match quiet {
            Quiet::No | Quiet::Ok => Some(resp),
            Quiet::Failures => None,
        };
    }

    let resp = match &cmd.control {
        Control::Query(t) => Some(query(screen, cmd, t)),

        Control::Display(d) => Some(display(screen, metrics, scroll_region, d)),

        Control::Delete(_) => {
            let action = match &cmd.control {
                Control::Delete(d) => d.action,
                _ => unreachable!("matched a delete command"),
            };
            Some(delete(screen, metrics, action))
        }

        Control::Transmit(_)
        | Control::TransmitAndDisplay { .. }
        | Control::TransmitAnimationFrame(_) => {
            // Only direct (t=d) data can be sent in chunks, so only a
            // direct command can continue a chunked load. A file, temporary
            // file, or shared memory command abandons the load and is
            // handled as a brand new transmission. Kitty does the same for
            // both image and animation frame loads. If the abandoned load
            // was replacing an image, that image is deleted too.
            let medium = cmd
                .transmission()
                .map(|t| t.medium)
                .unwrap_or(Medium::Direct);
            if screen.kitty_images.loading.is_some() && medium != Medium::Direct {
                abandon_load(screen, metrics);
            }

            // If we're transmitting, then our `q` setting value is complicated.
            // The `q` setting inherits the value from the starting command
            // unless `q` is set >= 1 on this command. If it is, then we save
            // that as the new `q` setting.
            if let Some(loading) = screen.kitty_images.loading.as_mut() {
                match cmd.quiet {
                    // q=0 we use whatever the start command value is.
                    Quiet::No => quiet = loading.quiet,

                    // q>=1 we use the new value.
                    q => loading.quiet = q,
                }
            }

            Some(match &cmd.control {
                Control::TransmitAnimationFrame(_) => {
                    transmit_animation_frame(screen, metrics, scroll_region, cmd)
                }
                _ => transmit(screen, metrics, scroll_region, cmd),
            })
        }

        Control::ControlAnimation(_) => Some(control_animation(screen, cmd)),

        Control::ComposeAnimation(_) => Some(compose_animation(screen, cmd)),
    };

    // Handle the quiet settings.
    let resp = resp?;
    match quiet {
        Quiet::No => (!resp.empty()).then_some(resp),
        Quiet::Ok => (!resp.ok()).then_some(resp),
        Quiet::Failures => None,
    }
}

/// Execute a "query" command.
///
/// This command attempts to load an image and report success or failure, but
/// never persists any of the command's state.
fn query(screen: &Screen, cmd: &Command, t: &super::graphics_command::Transmission) -> Response {
    // Query requires an image ID. We can't actually send a response without
    // an image ID either, but we return an error and the caller will log it.
    if t.image_id == 0 {
        return Response {
            message: "EINVAL: image ID required",
            ..Response::default()
        };
    }

    // Build a partial response to start.
    let mut result = Response {
        id: t.image_id,
        image_number: t.image_number,
        placement_id: t.placement_id,
        ..Response::default()
    };

    // A query must attempt a complete load, then discard the result without
    // changing image storage.
    let mut loading = match LoadingImage::init(cmd, screen.kitty_images.image_limits.clone()) {
        Ok(loading) => loading,
        Err(err) => {
            encode_error(&mut result, err);
            return result;
        }
    };

    match loading.complete() {
        Ok(mut img) => img.deinit(),
        Err(err) => encode_error(&mut result, err),
    }

    result
}

/// Transmit image data.
///
/// This loads the image, validates it, and puts it into screen storage. It
/// does not display the image by itself.
fn transmit(
    screen: &mut Screen,
    metrics: &CellMetrics,
    scroll_region: ScrollRegion,
    cmd: &Command,
) -> Response {
    let t = match cmd.transmission() {
        Some(t) => t,
        None => {
            return Response {
                message: "EINVAL: invalid data",
                ..Response::default()
            };
        }
    };

    // A chunked animation frame load is continued by a plain transmit action
    // when the client omits a=f on a later chunk.
    if screen
        .kitty_images
        .loading
        .as_ref()
        .is_some_and(|loading| loading.frame.is_some())
    {
        return transmit_animation_frame(screen, metrics, scroll_region, cmd);
    }

    let mut result = match screen.kitty_images.loading.as_ref() {
        // A load is in progress, so this command is a continuation chunk.
        // execute has already abandoned the load if this command used a
        // medium other than direct, so we know this chunk belongs here.
        Some(loading) => loading.response,
        None => Response {
            id: t.image_id,
            image_number: t.image_number,
            placement_id: t.placement_id,
            ..Response::default()
        },
    };

    let load = match load_and_add_image(screen, metrics, cmd) {
        Ok(load) => load,
        Err(err) => {
            encode_error(&mut result, err);
            return result;
        }
    };

    // If we're also displaying, then do that now. This function does both
    // transmit and transmit-and-display. The display might also be deferred
    // if it is multi-chunk.
    if let Some(mut d) = load.display {
        debug_assert!(!load.more);
        d.image_id = load.image_id;
        result = display(screen, metrics, scroll_region, &d);
    }

    // If there are more chunks expected we do not respond.
    if load.more {
        return Response::default();
    }

    // If the loaded image was assigned its ID automatically, not based on a
    // number or explicitly specified ID, then we don't respond.
    if load.implicit_id {
        return Response::default();
    }

    // After the image is added, set the ID in case it changed. The resulting
    // image number and placement ID never change.
    result.id = load.image_id;

    result
}

/// Display a previously transmitted image.
fn display(
    screen: &mut Screen,
    metrics: &CellMetrics,
    scroll_region: ScrollRegion,
    d: &Display,
) -> Response {
    // Display requires image ID or number.
    if d.image_id == 0 && d.image_number == 0 {
        return Response {
            message: "EINVAL: image ID or number required",
            ..Response::default()
        };
    }

    // Build up our response.
    let mut result = Response {
        id: d.image_id,
        image_number: d.image_number,
        placement_id: d.placement_id,
        ..Response::default()
    };

    // A virtual placement (U=1) cannot also be a relative placement.
    // Kitty checks this before even looking up the image.
    if d.virtual_placement && d.parent_id > 0 {
        result.message = "EINVAL: virtual placement cannot refer to a parent";
        return result;
    }

    // The cursor pin is read before the storage/page fields are split.
    let cursor_pin = screen.cursor_pin();
    let image_id;
    let location;
    let placement;
    {
        let pages = &mut screen.pages;
        let storage = &mut screen.kitty_images;

        // Verify the requested image exists if we have an ID.
        let img = if d.image_id != 0 {
            storage.image_by_id(d.image_id)
        } else {
            storage.image_by_number(d.image_number)
        };
        let Some(img) = img else {
            result.message = "ENOENT: image not found";
            return result;
        };

        // Make sure our response has the image id in case we looked up by
        // number.
        image_id = img.id;
        result.id = image_id;

        // Location where the placement will go.
        location = if d.virtual_placement {
            // Virtual placements are not tracked.
            Location::Virtual
        } else if d.parent_id == 0 {
            // No parent reference (P=): the placement is pinned to the
            // cursor. The cursor is always tracked but we don't want this
            // pin to move with the cursor.
            Location::Pin(pages.track_pin(cursor_pin))
        } else {
            // A parent reference makes this a relative placement: it is
            // positioned relative to the parent placement instead of the
            // cursor.

            // The key of the placement being created, when it is
            // addressable (an explicit placement ID). Needed for
            // self-parent and cycle detection.
            let child = (d.placement_id > 0).then(|| PlacementKey {
                image_id,
                placement_id: PlacementId::external(d.placement_id),
            });

            match storage.resolve_parent(pages, child, d.parent_id, d.parent_placement_id) {
                Ok(parent) => Location::Relative(Relative {
                    parent,
                    horizontal_offset: d.horizontal_offset,
                    vertical_offset: d.vertical_offset,
                }),
                Err(err) => {
                    result.message = match err {
                        ParentError::ParentImageNotFound => "ENOPARENT: parent image not found",
                        ParentError::ParentPlacementNotFound => {
                            "ENOPARENT: parent placement not found"
                        }
                        ParentError::SelfParent => "EINVAL: placement cannot be its own parent",
                        ParentError::Cycle => "ECYCLE: parent chain creates a cycle",
                        ParentError::TooDeep => "ETOODEEP: parent chain too deep",
                        ParentError::AncestorNotFound => "ENOENT: parent chain ancestor not found",
                    };
                    return result;
                }
            }
        };

        // Add the placement.
        let mut p = Placement {
            location,
            x_offset: d.x_offset,
            y_offset: d.y_offset,
            source_x: d.x,
            source_y: d.y,
            source_width: d.width,
            source_height: d.height,
            columns: d.columns,
            rows: d.rows,
            z: d.z,
        };

        let cell_offset = p.cell_offset(metrics);
        if metrics.cols != 0 && metrics.width_px / u32::from(metrics.cols) > 0 {
            p.x_offset = cell_offset.0;
        }
        if metrics.rows != 0 && metrics.height_px / u32::from(metrics.rows) > 0 {
            p.y_offset = cell_offset.1;
        }

        if storage
            .add_placement(pages, image_id, result.placement_id, p)
            .is_err()
        {
            p.deinit(pages);
            result.message = "ENOMEM: out of memory";
            return result;
        }

        placement = p;
    }

    // Apply cursor movement setting. This only applies to pin placements:
    // relative placements never move the cursor regardless of C=, just
    // like kitty.
    if let Location::Pin(_) = placement.location
        && d.cursor_movement == CursorMovement::After
    {
        let size = {
            let img = screen
                .kitty_images
                .image_by_id(image_id)
                .expect("placement image disappeared");
            placement.grid_size(img, metrics)
        };
        let pin = placement
            .pin(&screen.pages)
            .expect("pin placement has no pin");

        // We use the full-screen index operation to properly handle scroll
        // regions.
        let target_x = usize::from(pin.x).saturating_add(size.cols as usize);
        let wraps = target_x >= usize::from(metrics.cols);
        let requested_rows =
            (size.rows.saturating_sub(1) as usize).saturating_add(usize::from(wraps));

        // The requested row count comes from the application and can be as
        // large as u32. Calling index once for every row could therefore
        // leave the terminal unresponsive for a very long time.
        //
        // First allow enough calls to reach the bottom of the scroll region.
        // Each call after that scrolls the region by one row, so limit those
        // extra calls to one screen. This follows Kitty's behavior while
        // keeping the amount of work bounded.
        let cursor_y = i64::from(screen.cursor.y);
        let cursor_x = i64::from(screen.cursor.x);
        let rows_before_scroll: usize = if cursor_y >= scroll_region.top
            && cursor_y <= scroll_region.bottom
            && cursor_x >= scroll_region.left
            && cursor_x <= scroll_region.right
        {
            (scroll_region.bottom - cursor_y) as usize
        } else {
            0
        };
        let rows_to_move =
            requested_rows.min(rows_before_scroll.saturating_add(usize::from(metrics.rows)));
        for _ in 0..rows_to_move {
            index(screen);
        }

        // Kitty wraps once when the movement reaches the right edge;
        // otherwise it leaves the cursor immediately to the right of the
        // placement.
        screen.cursor.pending_wrap = false;
        screen.cursor_horizontal_absolute(if wraps { 0 } else { target_x as u16 });
    }

    result
}

/// Move the cursor down one row, scrolling the active area at the bottom.
fn index(screen: &mut Screen) {
    if screen.cursor.y + 1 < screen.pages.rows {
        screen.cursor_down(1);
    } else {
        let _ = screen.cursor_down_scroll();
    }
}

/// Transmit animation frame data (a=f).
///
/// Frame data is loaded exactly like image data, including chunking and every
/// transmission medium. Once complete it is composed into a frame of an
/// existing image's animation.
fn transmit_animation_frame(
    screen: &mut Screen,
    metrics: &CellMetrics,
    scroll_region: ScrollRegion,
    cmd: &Command,
) -> Response {
    let has_loading = screen.kitty_images.loading.is_some();
    let is_frame = screen
        .kitty_images
        .loading
        .as_ref()
        .is_some_and(|loading| loading.frame.is_some());

    // A chunk arriving while an ordinary image load is in progress continues
    // that load: the first frame is just the image.
    if has_loading && !is_frame {
        return transmit(screen, metrics, scroll_region, cmd);
    }

    let pages = &mut screen.pages;
    let storage = &mut screen.kitty_images;

    // A chunk arriving while a frame load is in progress continues it.
    if has_loading {
        let mut loading = storage.loading.take().expect("checked loading state above");
        let mut result = loading.response;

        if let Err(err) = loading.add_data(&cmd.data) {
            encode_error(&mut result, err);
            storage.loading = Some(loading);
            return result;
        }

        // If more chunks are expected we don't respond yet.
        let t = match cmd.transmission() {
            Some(t) => t,
            None => {
                storage.loading = Some(loading);
                return Response {
                    message: "EINVAL: invalid data",
                    ..Response::default()
                };
            }
        };
        if t.more_chunks {
            storage.loading = Some(loading);
            return Response::default();
        }

        let result = complete_animation_frame(storage, pages, &mut loading);
        loading.deinit();
        return result;
    }

    // We are starting our load, either the first frame or a subsequent frame.
    let f = match &cmd.control {
        Control::TransmitAnimationFrame(f) => *f,
        _ => unreachable!("matched a frame transmission"),
    };
    let t = f.transmission;
    let mut result = Response {
        id: t.image_id,
        image_number: t.image_number,
        placement_id: t.placement_id,
        frame: f.edit_frame,
        ..Response::default()
    };

    // A frame can only be added to an existing image.
    if t.image_id == 0 && t.image_number == 0 {
        result.message = "EINVAL: image ID or number required";
        return result;
    }

    let Some(img) = storage.image_by_id_or_number(t.image_id, t.image_number) else {
        result.message = "ENOENT: image not found";
        return result;
    };
    let image_id = img.id;
    let image_generation = img.generation;
    result.id = image_id;

    let mut loading = match LoadingImage::init(cmd, storage.image_limits.clone()) {
        Ok(loading) => loading,
        Err(err) => {
            encode_error(&mut result, err);
            return result;
        }
    };
    loading.frame = Some(super::graphics_image::FrameContext {
        cmd: f,
        image_generation,
    });
    loading.response.id = image_id;

    // Chunked: store the loading state and wait for the rest. The frame
    // parameters above are saved with it; continuation chunks contribute
    // only payload bytes.
    if t.more_chunks {
        storage.loading = Some(loading);
        return Response::default();
    }

    let result = complete_animation_frame(storage, pages, &mut loading);
    loading.deinit();
    result
}

/// Complete a fully loaded animation frame: validate it against its image and
/// compose it into the image's animation.
fn complete_animation_frame(
    storage: &mut ImageStorage,
    pages: &mut PageList,
    loading: &mut LoadingImage,
) -> Response {
    let mut result = loading.response;
    let f = match loading.frame {
        Some(frame) => frame.cmd,
        None => {
            result.message = "EINVAL: invalid data";
            return result;
        }
    };

    // Re-resolve the image: it may have been deleted, evicted, or replaced
    // while the frame data was being transmitted. The saved generation pins
    // the exact image the load started against.
    let image_number = loading.image.number;
    let image_generation = loading
        .frame
        .map(|frame| frame.image_generation)
        .unwrap_or(0);
    let (image_id, image_width, image_height) =
        match storage.image_by_id_or_number(loading.image.id, image_number) {
            Some(img) => {
                if img.generation != image_generation {
                    result.message = "ENOENT: image not found";
                    return result;
                }
                if img.data.bytes().is_none() {
                    result.message = "EINVAL: image data incomplete";
                    return result;
                }
                (img.id, img.width, img.height)
            }
            None => {
                result.message = "ENOENT: image not found";
                return result;
            }
        };

    // Finish decoding the frame data: decompression, PNG decoding, and length
    // validation all match image loading.
    let mut frame_img = match loading.complete() {
        Ok(img) => img,
        Err(err) => {
            encode_error(&mut result, err);
            return result;
        }
    };

    // The frame rectangle may not exceed the image's size. The x/y offsets are
    // deliberately not validated: composition clips, matching Kitty.
    if frame_img.width > image_width || frame_img.height > image_height {
        result.message = "EINVAL: frame dimensions exceed image";
        return result;
    }

    // All composition happens in RGBA; convert both sides as needed.
    if frame_img.format != Format::Rgba {
        let rgba = match frame_img.data.bytes() {
            Some(data) => rgba_from_format(frame_img.format, data),
            None => {
                result.message = "EINVAL: image data incomplete";
                return result;
            }
        };
        frame_img.data = Data::Complete(rgba);
        frame_img.format = Format::Rgba;
    }

    if let Err(err) = storage.convert_image_to_rgba(image_id) {
        encode_error(&mut result, storage_error(err));
        return result;
    }

    // Ensure the animation state exists before dispatching on frame numbers.
    {
        let img = storage
            .image_ptr_by_id_or_number(image_id, 0)
            .expect("image vanished after conversion");
        ensure_animation(img);
    }

    // Resolve the frame number: r in 1..count edits that existing frame,
    // anything else (including omitted) creates a new frame appended at
    // count+1. The resolved number is echoed in the response so clients can
    // learn assigned frame numbers.
    let count = storage
        .image_by_id(image_id)
        .and_then(|img| img.animation.as_ref())
        .map_or(1, |anim| anim.frame_count());
    let number = if f.edit_frame == 0 || f.edit_frame > count + 1 {
        count + 1
    } else {
        f.edit_frame
    };
    result.frame = number;

    let src = match frame_img.data.bytes() {
        Some(data) => data,
        None => {
            result.message = "EINVAL: image data incomplete";
            return result;
        }
    };

    if number == count + 1 {
        // Creating a new frame. The gap defaults to 40ms when omitted and a
        // negative gap creates a gapless (never shown) frame.
        let gap: u32 = if f.gap_ms > 0 {
            f.gap_ms as u32
        } else if f.gap_ms < 0 {
            0
        } else {
            DEFAULT_GAP_MS
        };

        // The base canvas frame must exist before we reserve space.
        if f.create_frame > 0
            && storage
                .image_by_id(image_id)
                .and_then(|img| img.frame_data(f.create_frame))
                .is_none()
        {
            result.message = "EINVAL: base frame not found";
            return result;
        }

        // Reserve room for the new frame, evicting other images if needed.
        // Eviction can remove images (never this one), so we re-resolve our
        // image afterwards to be safe.
        let frame_len = image_width as usize * image_height as usize * 4;
        if storage
            .reserve_animation_bytes(pages, image_id, frame_len)
            .is_err()
        {
            result.message = "ENOSPC: animation frame storage full";
            return result;
        }

        let mut canvas: Vec<u8> = Vec::new();
        if canvas.try_reserve_exact(frame_len).is_err() {
            storage.release_animation_bytes(frame_len);
            result.message = "ENOMEM: out of memory";
            return result;
        }
        canvas.resize(frame_len, 0);

        {
            let img = storage
                .image_by_id(image_id)
                .expect("image vanished during frame reservation");
            if f.create_frame > 0 {
                let base = img
                    .frame_data(f.create_frame)
                    .expect("base frame disappeared after validation");
                canvas[..base.len()].copy_from_slice(base);
            } else {
                fill_background(&mut canvas, f.background);
            }

            compose_rect(
                &mut canvas,
                img.width,
                img.height,
                src,
                frame_img.width,
                frame_img.height,
                f.x,
                f.y,
                f.composition_mode,
            );
        }

        let push_failed = {
            let img = storage
                .image_ptr_by_id_or_number(image_id, 0)
                .expect("image vanished after canvas composition");
            let anim = ensure_animation(img);
            if anim.frames.try_reserve(1).is_err() {
                true
            } else {
                anim.frames.push(Frame {
                    data: canvas,
                    gap_ms: gap,
                    pending_len: 0,
                });
                false
            }
        };
        if push_failed {
            storage.release_animation_bytes(frame_len);
            result.message = "ENOMEM: out of memory";
            return result;
        }

        // A new frame never changes the displayed frame (playback reaches it
        // later), but the storage content changed.
        storage.mark_mutated();
    } else {
        // Editing an existing frame. A nonzero gap also updates the frame's
        // gap; the 40ms default doesn't apply to edits.
        //
        // Unlike frame creation there is no byte reservation here: frames are
        // always stored at full image size, so the edit composes into the
        // existing buffer in place and storage usage cannot change. Kitty
        // likewise exempts frame edits from its quota check.
        //
        // A frame whose pixels have not arrived yet has no buffer to draw
        // into. The edit is refused before anything about the frame changes.
        if storage
            .image_by_id(image_id)
            .and_then(|img| img.frame_data(number))
            .is_none()
        {
            result.message = "EINVAL: frame data incomplete";
            return result;
        }

        let is_current = {
            let img = storage
                .image_ptr_by_id_or_number(image_id, 0)
                .expect("image vanished before frame edit");
            let width = img.width;
            let height = img.height;

            if f.gap_ms != 0 {
                let gap = if f.gap_ms > 0 { f.gap_ms as u32 } else { 0 };
                ensure_animation(img).set_gap_at(number - 1, gap);
            }

            let Some(dst) = frame_data_mut(img, number) else {
                result.message = "EINVAL: frame data incomplete";
                return result;
            };
            compose_rect(
                dst,
                width,
                height,
                src,
                frame_img.width,
                frame_img.height,
                f.x,
                f.y,
                f.composition_mode,
            );

            let current = img.animation.as_ref().map_or(0, |anim| anim.current_index);
            if number - 1 == current {
                // The displayed pixels changed; restart the frame's gap timer
                // like Kitty's re-upload does.
                if let Some(anim) = img.animation.as_mut() {
                    anim.frame_shown_at_ms = None;
                }
                true
            } else {
                false
            }
        };

        if is_current {
            storage.mark_image_content_changed(image_id);
        } else {
            storage.mark_mutated();
        }
    }

    result
}

/// Control animation playback (a=a).
///
/// Successful commands never respond. The only possible responses are for a
/// missing image or identifier. Invalid key values are silently ignored,
/// matching Kitty.
fn control_animation(screen: &mut Screen, cmd: &Command) -> Response {
    let a: AnimationControl = match &cmd.control {
        Control::ControlAnimation(a) => *a,
        _ => unreachable!("matched a control animation command"),
    };
    let storage = &mut screen.kitty_images;

    let mut result = Response {
        id: a.image_id,
        image_number: a.image_number,
        placement_id: a.placement_id,
        ..Response::default()
    };
    if a.image_id == 0 && a.image_number == 0 {
        result.message = "EINVAL: image ID or number required";
        return result;
    }
    let Some(img) = storage.image_by_id_or_number(a.image_id, a.image_number) else {
        result.message = "ENOENT: image not found";
        return result;
    };
    let image_id = img.id;

    // Make sure animation state exists even if no playback keys are applied.
    {
        let img = storage
            .image_ptr_by_id_or_number(image_id, 0)
            .expect("image vanished before animation control");
        ensure_animation(img);
    }

    let count = storage
        .image_by_id(image_id)
        .and_then(|img| img.animation.as_ref())
        .map_or(1, |anim| anim.frame_count());

    // The keys below are applied independently and in the same order as Kitty.

    // Set a frame's gap (r= together with z=). This is the only way to give
    // the root frame a gap, since it is created gapless.
    if a.frame != 0 && a.frame <= count && a.gap_ms != 0 {
        let img = storage
            .image_ptr_by_id_or_number(image_id, 0)
            .expect("image vanished during gap update");
        let anim = ensure_animation(img);
        let gap = if a.gap_ms > 0 { a.gap_ms as u32 } else { 0 };
        anim.set_gap_at(a.frame - 1, gap);
        storage.mark_mutated();
    }

    // Set the current frame (c=), the client-driven animation primitive.
    if a.current_frame != 0 && a.current_frame <= count {
        let current = storage
            .image_by_id(image_id)
            .and_then(|img| img.animation.as_ref())
            .map_or(0, |anim| anim.current_index);
        if a.current_frame - 1 != current {
            {
                let img = storage
                    .image_ptr_by_id_or_number(image_id, 0)
                    .expect("image vanished during frame change");
                let anim = ensure_animation(img);
                anim.current_index = a.current_frame - 1;
                anim.frame_shown_at_ms = None;
            }
            storage.mark_image_content_changed(image_id);
        }
    }

    // Set the playback state (s=). Any state change resets the loop counter;
    // leaving the stopped state restarts the gap timer.
    if a.action != AnimationAction::Invalid {
        let new_state = match a.action {
            AnimationAction::Invalid => unreachable!("checked above"),
            AnimationAction::Stop => State::Stopped,
            AnimationAction::RunWait => State::Loading,
            AnimationAction::Run => State::Running,
        };
        {
            let img = storage
                .image_ptr_by_id_or_number(image_id, 0)
                .expect("image vanished during playback update");
            let anim = ensure_animation(img);
            let old = anim.state;
            anim.state = new_state;
            if old == State::Stopped && new_state != State::Stopped {
                anim.frame_shown_at_ms = None;
            }
            anim.current_loop = 0;
        }
        storage.mark_mutated();
    }

    // Set the loop count (v=), stored off by one per the protocol: v=1 loops
    // forever, v=n plays n-1 loops.
    if a.loops != 0 {
        let img = storage
            .image_ptr_by_id_or_number(image_id, 0)
            .expect("image vanished during loop update");
        ensure_animation(img).max_loops = a.loops - 1;
        storage.mark_mutated();
    }

    // Successful animation control commands never respond.
    Response::default()
}

/// Compose a rectangle of pixels from one animation frame onto another (a=c).
///
/// Frame 1 (the root frame) always exists, so this also works on images
/// without any animation state.
fn compose_animation(screen: &mut Screen, cmd: &Command) -> Response {
    let c: AnimationFrameComposition = match &cmd.control {
        Control::ComposeAnimation(c) => *c,
        _ => unreachable!("matched a compose animation command"),
    };
    let storage = &mut screen.kitty_images;

    let mut result = Response {
        id: c.image_id,
        image_number: c.image_number,
        placement_id: c.placement_id,
        ..Response::default()
    };
    if c.image_id == 0 && c.image_number == 0 {
        result.message = "EINVAL: image ID or number required";
        return result;
    }
    let Some(img) = storage.image_by_id_or_number(c.image_id, c.image_number) else {
        result.message = "ENOENT: image not found";
        return result;
    };
    let image_id = img.id;
    let image_width = img.width;
    let image_height = img.height;
    result.id = image_id;
    if img.data.bytes().is_none() {
        result.message = "EINVAL: image data incomplete";
        return result;
    }

    // Both frames must exist. Note that r is the source frame and c the
    // destination; the spec's reference table describes these backwards (see
    // AnimationFrameComposition).
    if img.frame_data(c.source_frame).is_none() {
        result.message = "ENOENT: source frame not found";
        return result;
    }
    if img.frame_data(c.dest_frame).is_none() {
        result.message = "ENOENT: destination frame not found";
        return result;
    }

    // Rectangle validation is done in u64 so untrusted 32-bit values can't
    // overflow. Out-of-bounds rectangles are errors here, unlike a=f which
    // clips.
    let width: u64 = if c.width > 0 {
        u64::from(c.width)
    } else {
        u64::from(image_width)
    };
    let height: u64 = if c.height > 0 {
        u64::from(c.height)
    } else {
        u64::from(image_height)
    };
    if u64::from(c.x) + width > u64::from(image_width)
        || u64::from(c.y) + height > u64::from(image_height)
    {
        result.message = "EINVAL: destination rectangle out of bounds";
        return result;
    }
    if u64::from(c.left_edge) + width > u64::from(image_width)
        || u64::from(c.top_edge) + height > u64::from(image_height)
    {
        result.message = "EINVAL: source rectangle out of bounds";
        return result;
    }

    // Composing a frame onto itself requires non-overlapping rectangles.
    if c.source_frame == c.dest_frame {
        let x_min = u64::from(c.left_edge.min(c.x));
        let x_max = u64::from(c.left_edge.max(c.x));
        let y_min = u64::from(c.top_edge.min(c.y));
        let y_max = u64::from(c.top_edge.max(c.y));
        if x_max < x_min + width && y_max < y_min + height {
            result.message = "EINVAL: source and destination rectangles overlap";
            return result;
        }
    }

    // All composition happens in RGBA.
    if let Err(err) = storage.convert_image_to_rgba(image_id) {
        encode_error(&mut result, storage_error(err));
        return result;
    }

    // The rectangles were validated disjoint above, so in-place composition
    // within one frame is well-defined. Different frames use `mem::take` so
    // the source and destination never alias; the same frame is composed from
    // a copy of the source pixels.
    let same_frame = c.source_frame == c.dest_frame;
    let taken = if same_frame {
        None
    } else {
        storage
            .image_ptr_by_id_or_number(image_id, 0)
            .and_then(|img| take_frame_data(img, c.source_frame))
    };
    let copied = if same_frame {
        storage
            .image_by_id(image_id)
            .and_then(|img| clone_frame_data(img, c.source_frame))
    } else {
        None
    };
    let Some(src) = taken.as_deref().or(copied.as_deref()) else {
        result.message = "ENOENT: source frame not found";
        return result;
    };

    {
        let img = storage
            .image_ptr_by_id_or_number(image_id, 0)
            .expect("image vanished during composition");
        let Some(dst) = frame_data_mut(img, c.dest_frame) else {
            result.message = "ENOENT: destination frame not found";
            return result;
        };
        compose_canvas_rect(
            dst,
            src,
            image_width,
            width as u32,
            height as u32,
            c.left_edge,
            c.top_edge,
            c.x,
            c.y,
            c.composition_mode,
        );
    }

    if let Some(data) = taken
        && let Some(img) = storage.image_ptr_by_id_or_number(image_id, 0)
    {
        restore_frame_data(img, c.source_frame, data);
    }

    // If the destination is the displayed frame then the on-screen content
    // changed.
    let current = storage
        .image_by_id(image_id)
        .and_then(|img| img.animation.as_ref())
        .map_or(0, |anim| anim.current_index);
    if c.dest_frame - 1 == current {
        storage.mark_image_content_changed(image_id);
    } else {
        storage.mark_mutated();
    }

    result
}

/// Get or lazily create the animation state for an image.
fn ensure_animation(img: &mut Image) -> &mut Animation {
    img.animation
        .get_or_insert_with(|| Box::new(Animation::default()))
}

/// The bytes of an animation frame, mutably.
fn frame_data_mut(img: &mut Image, number: u32) -> Option<&mut [u8]> {
    match number {
        0 => None,
        1 => match &mut img.data {
            Data::Complete(data) => Some(data.as_mut_slice()),
            Data::Pending(_) => None,
        },
        _ => {
            let anim = img.animation.as_mut()?;
            let frame = anim.frames.get_mut(number as usize - 2)?;
            if frame.is_pending() {
                None
            } else {
                Some(frame.data.as_mut_slice())
            }
        }
    }
}

/// Take the bytes of an animation frame out of an image.
fn take_frame_data(img: &mut Image, number: u32) -> Option<Vec<u8>> {
    match number {
        0 => None,
        1 => match &mut img.data {
            Data::Complete(data) => Some(std::mem::take(data)),
            Data::Pending(_) => None,
        },
        _ => {
            let anim = img.animation.as_mut()?;
            let frame = anim.frames.get_mut(number as usize - 2)?;
            (!frame.is_pending()).then(|| std::mem::take(&mut frame.data))
        }
    }
}

/// Put frame bytes previously taken by [`take_frame_data`] back.
fn restore_frame_data(img: &mut Image, number: u32, data: Vec<u8>) {
    match number {
        0 => {}
        1 => img.data = Data::Complete(data),
        _ => {
            if let Some(anim) = img.animation.as_mut()
                && let Some(frame) = anim.frames.get_mut(number as usize - 2)
            {
                frame.data = data;
            }
        }
    }
}

/// Copy the bytes of an animation frame.
fn clone_frame_data(img: &Image, number: u32) -> Option<Vec<u8>> {
    match number {
        0 => None,
        1 => img.data.bytes().map(<[u8]>::to_vec),
        _ => {
            let anim = img.animation.as_ref()?;
            let frame = anim.frames.get(number as usize - 2)?;
            (!frame.is_pending()).then(|| frame.data.clone())
        }
    }
}

/// Apply a delete command.
fn delete(screen: &mut Screen, metrics: &CellMetrics, action: DeleteAction) -> Response {
    let cursor = cursor_point(screen);
    {
        let pages = &mut screen.pages;
        let storage = &mut screen.kitty_images;

        // Every delete command aborts an incomplete chunked upload, along with
        // the image that the upload was replacing.
        abandon_load_parts(storage, pages, metrics, cursor);

        // Then perform the actual deletion request, too.
        storage.delete(pages, metrics, cursor, action);
    }

    // Delete never responds on success.
    Response::default()
}

/// The cursor position as an active-area point.
fn cursor_point(screen: &Screen) -> Point {
    Point::Active(Coordinate {
        x: screen.cursor.x,
        y: u32::from(screen.cursor.y),
    })
}

/// Returns the ID of the image that `loading` will replace, or `None` if it
/// doesn't replace one.
///
/// Only an image transmitted with an explicit ID (i=) replaces an image, and
/// only if an image with that ID exists. This function doesn't check that it
/// exists, because deleting a missing image does nothing. These loads never
/// replace an image:
///
///   - A load with an image number (I=) or no ID at all. We assign it a fresh
///     ID, which no other image uses.
///   - An animation frame load (a=f). It adds a frame to its image rather than
///     replacing it.
fn replaced_image_id(loading: &LoadingImage) -> Option<u32> {
    if loading.frame.is_some() {
        return None;
    }
    let img = &loading.image;
    if img.number > 0 || img.metadata.implicit_id {
        return None;
    }
    (img.id > 0).then_some(img.id)
}

/// Delete the image with `image_id` and all of its placements because a
/// transmission that reused its ID has ended.
///
/// This is the same as the delete command `a=d,d=I,i=<image_id>`. The
/// uppercase form matters: it also frees any other image that is left with no
/// placements because they were placed relative to this one.
fn delete_replaced_image(
    storage: &mut ImageStorage,
    pages: &mut PageList,
    metrics: &CellMetrics,
    cursor: Point,
    image_id: u32,
) {
    storage.delete(
        pages,
        metrics,
        cursor,
        DeleteAction::Id {
            image_id,
            placement_id: 0,
            delete: true,
        },
    );
}

/// Abandon the chunked load in progress, if there is one, and discard the data
/// it received so far.
///
/// If the load was replacing an image, that image is deleted too. The client
/// asked for the old image to go away when it reused the ID, so abandoning the
/// replacement doesn't bring the old image back. See [`load_and_add_image`]
/// for when the old image is deleted otherwise.
fn abandon_load(screen: &mut Screen, metrics: &CellMetrics) {
    let cursor = cursor_point(screen);
    let pages = &mut screen.pages;
    let storage = &mut screen.kitty_images;
    abandon_load_parts(storage, pages, metrics, cursor);
}

/// [`abandon_load`] over already-split screen fields.
fn abandon_load_parts(
    storage: &mut ImageStorage,
    pages: &mut PageList,
    metrics: &CellMetrics,
    cursor: Point,
) {
    let Some(loading) = storage.loading.take() else {
        return;
    };
    let replaced = replaced_image_id(&loading);
    loading.destroy();
    if let Some(id) = replaced {
        delete_replaced_image(storage, pages, metrics, cursor, id);
    }
}

/// The successful result of [`load_and_add_image`].
struct Loaded {
    /// The image's (possibly assigned) ID.
    image_id: u32,
    /// True when the ID was assigned automatically rather than by the client.
    implicit_id: bool,
    /// True when more chunks are expected and the image is not stored yet.
    more: bool,
    /// Display settings to apply after a transmit-and-display.
    display: Option<Display>,
}

/// Load the image that `cmd` transmits and add it to storage. A chunked
/// transmission (m=1) is only added to storage on its final chunk (m=0) and
/// until then the result has `more` set.
///
/// Transmitting an image with the ID of an existing image replaces it. The old
/// image and all of its placements are deleted, as the Kitty graphics protocol
/// requires. Placements are not carried over to the new image, so the client
/// must place it again.
///
/// The old image is deleted when the transmission ends, not when it begins.
/// That keeps the old image on screen while the chunks of its replacement
/// arrive, instead of showing nothing for a few frames. If the transmission
/// fails or is abandoned (see [`abandon_load`]), the old image is still
/// deleted, so every way a transmission ends leaves the same images behind as
/// deleting the old image at the start would.
fn load_and_add_image(
    screen: &mut Screen,
    metrics: &CellMetrics,
    cmd: &Command,
) -> Result<Loaded, ImageError> {
    let t = cmd.transmission().ok_or(ImageError::InvalidData)?;
    let cursor = cursor_point(screen);
    let pages = &mut screen.pages;
    let storage = &mut screen.kitty_images;

    // Determine our image. This also handles chunking and early exit.
    let mut loading = if let Some(existing) = storage.loading.take() {
        // If this chunk is rejected, the image being replaced is deleted. The
        // load itself stays in progress, so a later chunk can still complete
        // it.
        let mut existing = existing;
        if let Err(err) = existing.add_data(&cmd.data) {
            if let Some(id) = replaced_image_id(&existing) {
                delete_replaced_image(storage, pages, metrics, cursor, id);
            }
            storage.loading = Some(existing);
            return Err(err);
        }

        // If we have more then we're done.
        if t.more_chunks {
            let loaded = Loaded {
                image_id: existing.image.id,
                implicit_id: existing.image.metadata.implicit_id,
                more: true,
                display: None,
            };
            storage.loading = Some(existing);
            return Ok(loaded);
        }

        // We have no more chunks, so we're going to complete the image.
        existing
    } else {
        // If the transmission can't start, the image it would replace is
        // deleted. There is no LoadingImage to pass to replaced_image_id yet,
        // but a nonzero i= is always an explicit ID.
        match LoadingImage::init(cmd, storage.image_limits.clone()) {
            Ok(loading) => loading,
            Err(err) => {
                if t.image_id > 0 {
                    delete_replaced_image(storage, pages, metrics, cursor, t.image_id);
                }
                return Err(err);
            }
        }
    };

    // If the image has no ID, we assign one.
    if loading.image.id == 0 {
        if loading.image.number > 0 {
            loading.image.id = storage.next_image_id(ImageIdMode::Explicit);
        } else {
            loading.image.id = storage.next_image_id(ImageIdMode::Implicit);
            loading.image.metadata.implicit_id = true;
        }
    }

    // From here on, a failure deletes the image being replaced. This must come
    // after the ID assignment above, so that a load with an assigned ID is
    // never treated as a replacement.
    let replaced = replaced_image_id(&loading);

    // If this is chunked, this is the beginning of a new chunked transmission.
    if t.more_chunks {
        let loaded = Loaded {
            image_id: loading.image.id,
            implicit_id: loading.image.metadata.implicit_id,
            more: true,
            display: None,
        };
        storage.loading = Some(loading);
        return Ok(loaded);
    }

    // Validate and store our image. The old image is deleted only once the new
    // one is valid, right before the new one takes its ID.
    let img = match loading.complete() {
        Ok(img) => img,
        Err(err) => {
            if let Some(id) = replaced {
                delete_replaced_image(storage, pages, metrics, cursor, id);
            }
            return Err(err);
        }
    };
    if let Some(id) = replaced {
        delete_replaced_image(storage, pages, metrics, cursor, id);
    }

    let image_id = img.id;
    let implicit_id = img.metadata.implicit_id;

    // Get our display settings before releasing the loading state.
    let display = loading.display;

    if storage.add_image(pages, img).is_err() {
        // `img` was consumed by `add_image`; the replacement was already
        // deleted above.
        return Err(ImageError::OutOfMemory);
    }

    // Ensure we deinit the loading state because we're done.
    loading.deinit();

    Ok(Loaded {
        image_id,
        implicit_id,
        more: false,
        display,
    })
}

/// Map a storage error onto the image error surface.
const fn storage_error(_err: StorageError) -> ImageError {
    // Storage only fails on allocation, matching upstream's allocator errors.
    ImageError::OutOfMemory
}

/// Encode an error code into a message for a response.
const fn encode_error(r: &mut Response, err: ImageError) {
    r.message = match err {
        ImageError::OutOfMemory => "ENOMEM: out of memory",
        ImageError::InsufficientData => "ENODATA: insufficient data",
        ImageError::InvalidData => "EINVAL: invalid data",
        ImageError::DecompressionFailed => "EINVAL: decompression failed",
        ImageError::FilePathTooLong => "EINVAL: file path too long",
        ImageError::TemporaryFileNotInTempDir => "EINVAL: temporary file not in temp dir",
        ImageError::TemporaryFileNotNamedCorrectly => "EINVAL: temporary file not named correctly",
        ImageError::UnsupportedFormat => "EINVAL: unsupported format",
        ImageError::UnsupportedMedium => "EINVAL: unsupported medium",
        ImageError::UnsupportedDepth => "EINVAL: unsupported pixel depth",
        ImageError::DimensionsRequired => "EINVAL: dimensions required",
        ImageError::DimensionsTooLarge => "EINVAL: dimensions too large",
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::kitty::graphics_command::{Parser, Transmission};
    use crate::terminal::screen::Options;
    use crate::terminal::size::CellCountInt;

    /// A screen matching upstream `Terminal.init` test defaults: scrollback is
    /// enabled so bounded cursor scrolling can create history.
    fn screen(cols: CellCountInt, rows: CellCountInt) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: None,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    /// Cell metrics with no pixel geometry, matching a terminal whose pixel
    /// size has not been set.
    fn metrics(cols: CellCountInt, rows: CellCountInt) -> CellMetrics {
        CellMetrics::new(cols, rows, 0, 0)
    }

    fn region(metrics: &CellMetrics) -> ScrollRegion {
        ScrollRegion::full(metrics.rows, metrics.cols)
    }

    fn exec(screen: &mut Screen, metrics: &CellMetrics, cmd: &Command) -> Option<Response> {
        execute(screen, metrics, region(metrics), cmd)
    }

    fn parse(input: &str) -> Command {
        Parser::parse_string(input.as_bytes()).unwrap()
    }

    fn run(screen: &mut Screen, metrics: &CellMetrics, input: &str) -> Option<Response> {
        let cmd = parse(input);
        exec(screen, metrics, &cmd)
    }

    fn response_string(resp: &Response) -> String {
        let mut out = String::new();
        resp.encode(&mut out).unwrap();
        out
    }

    fn placement_key(image_id: u32, placement_id: u32) -> PlacementKey {
        PlacementKey {
            image_id,
            placement_id: PlacementId::external(placement_id),
        }
    }

    #[test]
    fn kittygfx_query_validates_image_data() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        let cmd = Command {
            control: Control::Query(Transmission {
                format: Format::Rgb,
                width: 1,
                height: 1,
                image_id: 31,
                ..Transmission::default()
            }),
            quiet: Quiet::No,
            // A 1x1 RGB image requires three bytes.
            data: vec![0, 0],
        };

        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(!resp.ok());
        assert_eq!(31, resp.id);
        assert_eq!("EINVAL: invalid data", resp.message);
        assert_eq!(0, t.kitty_images.images.len());
    }

    #[test]
    fn kittygfx_valid_query_does_not_replace_or_store_image() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Store a red pixel under the same ID used by the query.
        let cmd = parse("a=t,f=24,s=1,v=1,i=31;/wAA");
        assert!(exec(&mut t, &m, &cmd).unwrap().ok());

        let cmd = Command {
            control: Control::Query(Transmission {
                format: Format::Rgb,
                width: 1,
                height: 1,
                image_id: 31,
                ..Transmission::default()
            }),
            quiet: Quiet::No,
            data: vec![0, 0, 0],
        };

        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(resp.ok());
        assert_eq!(1, t.kitty_images.images.len());
        assert_eq!(
            &[255, 0, 0],
            t.kitty_images
                .image_by_id(31)
                .unwrap()
                .data
                .bytes()
                .unwrap()
        );
    }

    #[test]
    fn kittygfx_image_id_and_number_are_mutually_exclusive_for_every_action() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        let inputs = [
            "a=q,f=24,s=1,v=1,i=1,I=2,p=3;AAAA",
            "a=t,f=24,s=1,v=1,i=1,I=2,p=3;AAAA",
            "a=T,f=24,s=1,v=1,i=1,I=2,p=3;AAAA",
            "a=p,i=1,I=2,p=3",
            "a=d,d=a,i=1,I=2,p=3",
            "a=f,i=1,I=2,p=3;AAAA",
            "a=a,i=1,I=2,p=3",
            "a=c,i=1,I=2,p=3",
        ];

        for input in inputs {
            let cmd = parse(input);
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!(1, resp.id);
            assert_eq!(2, resp.image_number);
            assert_eq!(3, resp.placement_id);
            assert_eq!(
                "EINVAL: image ID and number are mutually exclusive",
                resp.message
            );
            assert_eq!(
                "\x1b_Gi=1,I=2,p=3;EINVAL: image ID and number are mutually exclusive\x1b\\",
                response_string(&resp)
            );
        }

        assert_eq!(0, t.kitty_images.images.len());
        assert_eq!(0, t.kitty_images.placements.len());
    }

    #[test]
    fn kittygfx_conflicting_identifiers_are_rejected_before_mutation() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Store an image so a buggy put would succeed and mutate placement
        // state.
        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Directly constructed commands must receive the same validation as
        // commands produced by the parser.
        {
            let cmd = Command {
                control: Control::Display(Display {
                    image_id: 1,
                    image_number: 2,
                    placement_id: 7,
                    cursor_movement: CursorMovement::None,
                    ..Display::default()
                }),
                quiet: Quiet::No,
                data: Vec::new(),
            };
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!(1, resp.id);
            assert_eq!(2, resp.image_number);
            assert_eq!(7, resp.placement_id);
            assert_eq!(0, t.kitty_images.placements.len());
        }

        // Add a real placement so a buggy delete would remove it.
        {
            let cmd = parse("a=p,i=1,p=7,C=1");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
            assert_eq!(1, t.kitty_images.placements.len());
        }

        {
            let cmd = parse("a=d,d=i,i=1,I=2,p=7");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!(1, t.kitty_images.placements.len());
        }

        // q=2 suppresses the required error response but not the validation.
        {
            let cmd = parse("a=d,d=i,i=1,I=2,p=7,q=2");
            assert!(exec(&mut t, &m, &cmd).is_none());
            assert_eq!(1, t.kitty_images.placements.len());
        }
    }

    #[test]
    fn kittygfx_chunked_success_response_uses_initial_identifiers() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=2,I=93,p=7,m=1;AAAA");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }

        {
            let cmd = parse("m=0;AAAA");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(resp.ok());
            assert_eq!(1, resp.id);
            assert_eq!(93, resp.image_number);
            assert_eq!(7, resp.placement_id);
            assert_eq!("\x1b_Gi=1,I=93,p=7;OK\x1b\\", response_string(&resp));
        }
    }

    #[test]
    fn kittygfx_chunked_error_response_uses_initial_identifiers() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=41,p=7,m=1;AA==");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }

        {
            let cmd = parse("m=0;AA==");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!(41, resp.id);
            assert_eq!(7, resp.placement_id);
            assert_eq!("EINVAL: invalid data", resp.message);
        }
    }

    #[test]
    fn kittygfx_more_chunks_with_q1() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Initial chunk has q=1.
        {
            let cmd = parse("a=T,f=24,t=d,i=1,s=1,v=2,c=10,r=1,m=1,q=1;////");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }

        // Subsequent chunk has no q but should respect initial.
        {
            let cmd = parse("m=0;////");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
    }

    #[test]
    fn kittygfx_more_chunks_with_q0() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Initial chunk has q=0.
        {
            let cmd = parse("a=t,f=24,t=d,s=1,v=2,c=10,r=1,m=1,i=1,q=0;////");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }

        // Subsequent chunk has no q so should respond OK.
        {
            let cmd = parse("m=0;////");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(resp.ok());
        }
    }

    #[test]
    fn kittygfx_more_chunks_with_chunk_increasing_q() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Initial chunk has q=0.
        {
            let cmd = parse("a=t,f=24,t=d,s=1,v=2,c=10,r=1,m=1,i=1,q=0;////");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }

        // Subsequent chunk sets q=1 so should not respond.
        {
            let cmd = parse("m=0,q=1;////");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
    }

    #[test]
    fn kittygfx_delete_aborts_chunked_image_load() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Begin a two-chunk RGB image, then interrupt it with a delete.
        {
            let cmd = parse("a=t,f=24,s=1,v=2,i=1,m=1;AAAA");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        assert!(t.kitty_images.loading.is_some());

        {
            let cmd = parse("a=d");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        assert!(t.kitty_images.loading.is_none());

        // A fresh chunked upload must start from empty state after the delete.
        {
            let cmd = parse("a=t,f=24,s=1,v=2,i=1,m=1;AAAA");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        {
            let cmd = parse("m=0;AAAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(6, t.kitty_images.image_by_id(1).unwrap().data.len());
    }

    /// A temporary file that removes itself when dropped.
    struct TempFile(std::path::PathBuf);

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// Base64-encode bytes using the Kitty protocol alphabet.
    fn base64_encode(data: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let b0 = chunk[0];
            let b1 = chunk.get(1).copied().unwrap_or(0);
            let b2 = chunk.get(2).copied().unwrap_or(0);
            out.push(ALPHABET[(b0 >> 2) as usize] as char);
            out.push(ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            if chunk.len() > 1 {
                out.push(ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(ALPHABET[(b2 & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    /// Write `data` to a unique temporary file and return the file handle plus
    /// its base64-encoded absolute path, ready to use as a `t=f` payload.
    fn test_file_payload(data: &[u8]) -> (TempFile, String) {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "teal-kitty-image-{}-{unique}.data",
            std::process::id()
        ));
        std::fs::write(&path, data).unwrap();
        let encoded = base64_encode(path.to_str().unwrap().as_bytes());
        (TempFile(path), encoded)
    }

    #[test]
    fn kittygfx_non_direct_transmission_abandons_chunked_image_load() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Allow file (t=f) transmissions and write a 1x1 RGB image file.
        t.kitty_images.image_limits.file = true;
        let (_file, payload) = test_file_payload(&[1, 2, 3]);

        // Begin a two-chunk RGB image.
        {
            let cmd = parse("a=t,f=24,s=1,v=2,i=1,m=1;AAAA");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        assert!(t.kitty_images.loading.is_some());

        // A file transmission can't be a continuation chunk, so it abandons
        // the load and transmits a new image from the file.
        {
            let input = format!("a=t,t=f,f=24,s=1,v=1,i=2;{payload}");
            let cmd = parse(&input);
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(resp.ok());
            assert_eq!(2, resp.id);
        }
        assert!(t.kitty_images.loading.is_none());
        assert!(t.kitty_images.image_by_id(1).is_none());
        assert_eq!(
            &[1, 2, 3],
            t.kitty_images.image_by_id(2).unwrap().data.bytes().unwrap()
        );
    }

    #[test]
    fn kittygfx_uppercase_id_delete_preserves_image_when_placement_does_not_match() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Store an unplaced 1x1 RGB image.
        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;AAAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Uppercase deletion may free data only if the named placement matched.
        {
            let cmd = parse("a=d,d=I,i=1,p=7");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }

        assert!(t.kitty_images.image_by_id(1).is_some());
    }

    #[test]
    fn kittygfx_default_format_is_rgba() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        let cmd = parse("a=t,t=d,i=1,s=1,v=2,c=10,r=1;///////////");
        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(resp.ok());

        let img = t.kitty_images.image_by_id(1).unwrap();
        assert_eq!(Format::Rgba, img.format);
    }

    #[test]
    fn kittygfx_test_valid_u32_expect_invalid_image_id() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        let resp = run(&mut t, &m, "a=p,i=4294967295").unwrap();
        assert!(!resp.ok());
        assert_eq!("ENOENT: image not found", resp.message);
    }

    #[test]
    fn kittygfx_test_valid_i32_expect_invalid_image_id() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        let resp = run(&mut t, &m, "a=p,i=1,z=-2147483648").unwrap();
        assert!(!resp.ok());
        assert_eq!("ENOENT: image not found", resp.message);
    }

    #[test]
    fn kittygfx_no_response_with_no_image_id_or_number() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        assert!(run(&mut t, &m, "a=t,f=24,t=d,s=1,v=2,c=10,r=1,i=0,I=0;////////").is_none());
    }

    #[test]
    fn kittygfx_no_response_with_no_image_id_or_number_load_and_display() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        assert!(run(&mut t, &m, "a=T,f=24,t=d,s=1,v=2,c=10,r=1,i=0,I=0;////////").is_none());
    }

    #[test]
    fn kittygfx_retransmit_same_id_gets_fresh_image_generation() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Transmit a 1x2 RGB image with id=1.
        {
            let cmd = parse("a=t,t=d,f=24,i=1,s=1,v=2;////////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        let gen1 = t.kitty_images.image_by_id(1).unwrap().generation;
        assert!(gen1 > 0);
        assert_eq!(gen1, t.kitty_images.generation);

        // Retransmit the same id with the same dimensions/length.
        {
            let cmd = parse("a=t,t=d,f=24,i=1,s=1,v=2;AAAAAAAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        let gen2 = t.kitty_images.image_by_id(1).unwrap().generation;
        assert!(gen2 > gen1);
        assert_eq!(gen2, t.kitty_images.generation);
    }

    #[test]
    fn kittygfx_retransmit_same_id_removes_existing_placements() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);
        let tracked = t.pages.count_tracked_pins();

        // Transmit and display an image, then add anonymous and named
        // placements.
        {
            let cmd = parse("a=T,t=d,f=24,i=1,s=1,v=2,C=1;////////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        {
            let cmd = parse("a=p,i=1,C=1");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        {
            let cmd = parse("a=p,i=1,p=7,C=1");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(3, t.kitty_images.placements.len());
        assert_eq!(tracked + 3, t.pages.count_tracked_pins());

        // Retransmitting replaces the image and must delete every old
        // placement. Plain a=t creates no replacement placement of its own.
        {
            let cmd = parse("a=t,t=d,f=24,i=1,s=1,v=2;AAAAAAAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(0, t.kitty_images.placements.len());
        assert_eq!(tracked, t.pages.count_tracked_pins());

        // a=T creates one new placement after deleting the previous image and
        // placements, so repeated redraws remain bounded at one placement.
        {
            let cmd = parse("a=T,t=d,f=24,i=1,s=1,v=2,C=1;////////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        {
            let cmd = parse("a=T,t=d,f=24,i=1,s=1,v=2,C=1;AAAAAAAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(1, t.kitty_images.placements.len());
        assert_eq!(tracked + 1, t.pages.count_tracked_pins());
    }

    #[test]
    fn kittygfx_chunked_retransmit_same_id_keeps_image_until_it_ends() {
        // Every way that a chunked replacement of image 1 can end, and whether
        // image 1 exists afterwards. The old image is 1x2 RGB.
        let cases: [(&str, Option<usize>); 3] = [
            // The final chunk completes a 1x4 RGB image.
            ("m=0;AAAAAAAAAAAA", Some(12)),
            // The final chunk leaves too few bytes for the image.
            ("m=0;AA==", None),
            // A delete command for another image aborts the load.
            ("a=d,d=I,i=2", None),
        ];

        for (end, data_len) in cases {
            let mut t = screen(5, 5);
            let m = metrics(5, 5);
            let tracked = t.pages.count_tracked_pins();

            // Store and display the old image.
            {
                let cmd = parse("a=T,t=d,f=24,i=1,s=1,v=2,C=1;////////");
                assert!(exec(&mut t, &m, &cmd).unwrap().ok());
            }
            let generation = t.kitty_images.generation;

            // Starting a replacement for the same explicit ID changes
            // nothing: the old image and its placement stay.
            {
                let cmd = parse("a=t,t=d,f=24,i=1,s=1,v=4,m=1;AAAA");
                assert!(exec(&mut t, &m, &cmd).is_none());
            }
            assert!(t.kitty_images.loading.is_some());
            assert_eq!(6, t.kitty_images.image_by_id(1).unwrap().data.len());
            assert_eq!(1, t.kitty_images.placements.len());
            assert_eq!(generation, t.kitty_images.generation);

            // However the replacement ends, the old image and its placement
            // are gone.
            {
                let cmd = parse(end);
                let _ = exec(&mut t, &m, &cmd);
            }
            assert!(t.kitty_images.loading.is_none());
            assert_eq!(0, t.kitty_images.placements.len());
            assert_eq!(tracked, t.pages.count_tracked_pins());
            assert_eq!(
                data_len,
                t.kitty_images.image_by_id(1).map(|img| img.data.len())
            );
        }
    }

    #[test]
    fn kittygfx_delete_then_retransmit_same_id_gets_fresh_generation() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Transmit and display, then delete everything (including image data),
        // then retransmit the same ID.
        {
            let cmd = parse("a=T,t=d,f=24,i=1,s=1,v=2,c=1,r=1;////////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        let gen1 = t.kitty_images.image_by_id(1).unwrap().generation;

        {
            let cmd = parse("a=d,d=A");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        assert!(t.kitty_images.image_by_id(1).is_none());
        let gen_delete = t.kitty_images.generation;
        assert!(gen_delete > gen1);

        {
            let cmd = parse("a=t,t=d,f=24,i=1,s=1,v=2;////////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        let gen2 = t.kitty_images.image_by_id(1).unwrap().generation;
        assert!(gen2 > gen1);
        assert!(gen2 > gen_delete);
    }

    #[test]
    fn kittygfx_display_clamps_cell_offsets() {
        let mut t = screen(5, 5);
        // 10 px per col, 20 px per row.
        let m = CellMetrics::new(5, 5, 50, 100);

        let cmd = parse("a=T,t=d,f=24,i=1,s=1,v=1,c=2,r=1,X=99,Y=99,C=1;AAAA");
        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(resp.ok());

        let placement = t.kitty_images.placements.values().next().unwrap();
        assert_eq!(9, placement.x_offset);
        assert_eq!(19, placement.y_offset);

        let actual = placement.pixel_size(t.kitty_images.image_by_id(1).unwrap(), &m);
        assert_eq!((11, 1), actual);
    }

    #[test]
    fn kittygfx_placement_bounds_cursor_movement_for_untrusted_dimensions() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        let cmd = parse("a=T,t=d,f=24,i=1,s=1,v=1,c=4294967295,r=4294967295;////");
        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(resp.ok());
        assert_eq!(1, t.kitty_images.placements.len());
        // Reaching the bottom takes four rows, then scrolling is capped to one
        // screen (five rows), matching Kitty's bounded screen-scroll behavior.
        assert_eq!(10, t.pages.scrollbar().total);
    }

    #[test]
    fn kittygfx_placement_moves_cursor_past_a_tall_image() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Load a one-pixel RGB image, then place it over the full width and
        // eight rows. Eight rows are taller than the screen but still within
        // Kitty's scroll budget.
        {
            let cmd = parse("a=t,t=d,f=24,i=1,s=1,v=1;////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        {
            let cmd = parse("a=p,i=1,p=1,c=5,r=8");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // A subsequent placement begins immediately after the first one
        // instead of overlapping it at the old one-screen movement cap.
        {
            let cmd = parse("a=p,i=1,p=2,C=1");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        let first = t
            .kitty_images
            .placements
            .get(&placement_key(1, 1))
            .copied()
            .unwrap();
        let second = t
            .kitty_images
            .placements
            .get(&placement_key(1, 2))
            .copied()
            .unwrap();
        let Location::Pin(first_pin) = first.location else {
            panic!("first placement is not pin-backed");
        };
        let Location::Pin(second_pin) = second.location else {
            panic!("second placement is not pin-backed");
        };
        let first_y = t
            .pages
            .point_from_pin(
                crate::terminal::point::Tag::Screen,
                t.pages.pin_get(first_pin),
            )
            .unwrap()
            .coord()
            .y;
        let second_y = t
            .pages
            .point_from_pin(
                crate::terminal::point::Tag::Screen,
                t.pages.pin_get(second_pin),
            )
            .unwrap()
            .coord()
            .y;
        assert_eq!(first_y + 8, second_y);
    }

    #[test]
    fn kittygfx_unknown_format_responds_with_einval() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        let cmd = parse("a=t,f=42,t=d,i=31,s=1,v=1;AAAA");
        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(!resp.ok());
        assert_eq!(31, resp.id);
        assert_eq!("EINVAL: unsupported format", resp.message);
        assert_eq!(0, t.kitty_images.images.len());
    }

    #[test]
    fn kittygfx_unknown_format_on_query_responds_with_einval() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        let cmd = parse("a=q,f=42,t=d,i=31,s=1,v=1;AAAA");
        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(!resp.ok());
        assert_eq!(31, resp.id);
        assert_eq!("EINVAL: unsupported format", resp.message);
    }

    #[test]
    fn kittygfx_zero_format_is_rgba() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Kitty treats f=0 as an absent f, i.e. RGBA.
        let cmd = parse("a=t,f=0,t=d,i=1,s=1,v=2,c=10,r=1;///////////");
        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(resp.ok());

        let img = t.kitty_images.image_by_id(1).unwrap();
        assert_eq!(Format::Rgba, img.format);
    }

    #[test]
    fn kittygfx_unknown_format_with_q3_has_no_response() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // q above 2 is out of range in the spec but Kitty suppresses
        // everything for anything above 1, so we must still parse it.
        let cmd = parse("a=t,f=42,t=d,i=31,q=3,s=1,v=1;AAAA");
        assert!(exec(&mut t, &m, &cmd).is_none());
    }

    #[test]
    fn kittygfx_out_of_range_display_keys_are_tolerated() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        let cmd = parse("a=T,f=24,t=d,i=31,s=1,v=1,C=2,U=2;AAAA");
        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(resp.ok());
        assert_eq!(31, resp.id);

        // U=2 must behave like U=1, so the placement is virtual.
        let placement = t.kitty_images.placements.values().next().unwrap();
        assert!(matches!(placement.location, Location::Virtual));
    }

    #[test]
    fn kittygfx_number_based_transmission_assigns_smallest_free_id() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Empty storage: the first free ID is 1, as in Kitty.
        {
            let cmd = parse("a=t,f=24,s=1,v=1,I=42;/wAA");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(resp.ok());
            assert_eq!(1, resp.id);
            assert_eq!(42, resp.image_number);
        }

        // Occupy ID 2 explicitly; the next number gets 3.
        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=2;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        {
            let cmd = parse("a=t,f=24,s=1,v=1,I=43;/wAA");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(resp.ok());
            assert_eq!(3, resp.id);
        }

        // Deleting ID 1 opens a gap that the next number fills.
        {
            let cmd = parse("a=d,d=I,i=1");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        {
            let cmd = parse("a=t,f=24,s=1,v=1,I=44;/wAA");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(resp.ok());
            assert_eq!(1, resp.id);
        }

        assert_eq!(3, t.kitty_images.images.len());
        assert_eq!(44, t.kitty_images.image_by_id(1).unwrap().number);
        assert_eq!(0, t.kitty_images.image_by_id(2).unwrap().number);
        assert_eq!(43, t.kitty_images.image_by_id(3).unwrap().number);
    }

    #[test]
    fn kittygfx_number_based_id_assignment_does_not_replace_client_image() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // A client stores and places a red pixel on the ID the old wrapping
        // counter would assign first.
        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=2147483647;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        {
            let cmd = parse("a=p,i=2147483647,C=1");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // A number-based transmission must not collide with it.
        {
            let cmd = parse("a=t,f=24,s=1,v=1,I=42;AAD/");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(resp.ok());
            assert_eq!(1, resp.id);
        }

        // The client's image and placement are untouched.
        assert_eq!(2, t.kitty_images.images.len());
        assert_eq!(1, t.kitty_images.placements.len());
        assert_eq!(
            &[255, 0, 0],
            t.kitty_images
                .image_by_id(2147483647)
                .unwrap()
                .data
                .bytes()
                .unwrap()
        );
    }

    #[test]
    fn kittygfx_implicit_id_assignment_does_not_replace_client_image() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // A client stores and places a red pixel on the ID the implicit
        // counter assigns first.
        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=2147483647;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        {
            let cmd = parse("a=p,i=2147483647,C=1");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Transmit without an ID or number: no response, and the counter skips
        // over the in-use ID instead of replacing that image.
        {
            let cmd = parse("a=t,f=24,s=1,v=1;AAD/");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }

        assert_eq!(2, t.kitty_images.images.len());
        assert_eq!(1, t.kitty_images.placements.len());
        assert_eq!(
            &[255, 0, 0],
            t.kitty_images
                .image_by_id(2147483647)
                .unwrap()
                .data
                .bytes()
                .unwrap()
        );
        let implicit = t.kitty_images.image_by_id(2147483648).unwrap();
        assert!(implicit.metadata.implicit_id);
        assert_eq!(&[0, 0, 255], implicit.data.bytes().unwrap());
    }

    #[test]
    fn kittygfx_relative_placement_with_missing_parent_image() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;AAAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // The parent image does not exist: the placement must be rejected with
        // ENOPARENT, nothing may be created, and the cursor must not move.
        {
            let cmd = parse("a=p,i=1,p=1,P=42,Q=1,H=2,V=2");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!("ENOPARENT: parent image not found", resp.message);
        }

        assert_eq!(0, t.kitty_images.placements.len());
        assert_eq!(0, t.cursor.x);
        assert_eq!(0, t.cursor.y);
    }

    #[test]
    fn kittygfx_relative_placement_with_missing_parent_placement() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        for input in ["a=t,f=24,s=1,v=1,i=1;AAAA", "a=t,f=24,s=1,v=1,i=2;AAAA"] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // The parent image exists but has no placements at all.
        {
            let cmd = parse("a=p,i=1,P=2");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!("ENOPARENT: parent placement not found", resp.message);
        }

        // The parent image has a placement, but not the requested one.
        {
            let cmd = parse("a=p,i=2,p=1,C=1");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        {
            let cmd = parse("a=p,i=1,P=2,Q=9");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!("ENOPARENT: parent placement not found", resp.message);
        }

        assert_eq!(1, t.kitty_images.placements.len());
    }

    #[test]
    fn kittygfx_relative_placement_cannot_parent_itself() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        for input in ["a=t,f=24,s=1,v=1,i=1;AAAA", "a=p,i=1,p=1,C=1"] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Explicitly via Q, and implicitly when the Q=0 fallback selects the
        // placement being replaced.
        for input in ["a=p,i=1,p=1,P=1,Q=1", "a=p,i=1,p=1,P=1"] {
            let cmd = parse(input);
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!("EINVAL: placement cannot be its own parent", resp.message);
        }

        // The original placement must be untouched.
        let p = t.kitty_images.placements.get(&placement_key(1, 1)).unwrap();
        assert!(matches!(p.location, Location::Pin(_)));
    }

    #[test]
    fn kittygfx_relative_placement_cycle() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        for input in [
            "a=t,f=24,s=1,v=1,i=1;AAAA",
            "a=p,i=1,p=1,C=1",
            "a=p,i=1,p=2,P=1,Q=1",
        ] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Replacing placement 1 with a parent of placement 2 would create the
        // cycle 1 -> 2 -> 1.
        {
            let cmd = parse("a=p,i=1,p=1,P=1,Q=2");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!("ECYCLE: parent chain creates a cycle", resp.message);
        }

        // The original placement must be untouched, keeping the stored chains
        // acyclic.
        let p = t.kitty_images.placements.get(&placement_key(1, 1)).unwrap();
        assert!(matches!(p.location, Location::Pin(_)));
    }

    #[test]
    fn kittygfx_relative_placement_chain_depth_limit() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        for input in ["a=t,f=24,s=1,v=1,i=1;AAAA", "a=p,i=1,p=1,C=1"] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Chains of up to parent_chain_limit (8) links must work: these
        // placements form the chain 9 -> 8 -> ... -> 2 -> 1.
        for id in 2..10 {
            let input = format!("a=p,i=1,p={id},P=1,Q={}", id - 1);
            let cmd = parse(&input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // One more link exceeds the limit.
        {
            let cmd = parse("a=p,i=1,p=10,P=1,Q=9");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!("ETOODEEP: parent chain too deep", resp.message);
        }

        assert_eq!(9, t.kitty_images.placements.len());
    }

    #[test]
    fn kittygfx_relative_placement_does_not_move_cursor() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // C is left at its default (move after) on the relative placement but
        // it must never move the cursor.
        for input in [
            "a=t,f=24,s=1,v=1,i=1;AAAA",
            "a=p,i=1,p=1,C=1",
            "a=p,i=1,p=2,P=1,Q=1,H=3,V=2,c=2,r=2",
        ] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(0, t.cursor.x);
        assert_eq!(0, t.cursor.y);

        // The stored placement carries the parent link and offsets.
        let p = t.kitty_images.placements.get(&placement_key(1, 2)).unwrap();
        let Location::Relative(rel) = p.location else {
            panic!("placement is not relative");
        };
        assert_eq!(placement_key(1, 1), rel.parent);
        assert_eq!(3, rel.horizontal_offset);
        assert_eq!(2, rel.vertical_offset);
    }

    #[test]
    fn kittygfx_virtual_placement_with_parent_rejected_before_image_lookup() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Kitty rejects U=1 + P= before checking that the image exists, so
        // this must not be ENOENT.
        let cmd = parse("a=p,i=42,U=1,P=1");
        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(!resp.ok());
        assert_eq!(
            "EINVAL: virtual placement cannot refer to a parent",
            resp.message
        );
    }

    #[test]
    fn kittygfx_deleting_a_parent_deletes_relative_placements_transitively() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Root (pin) <- child <- grandchild.
        for input in [
            "a=t,f=24,s=1,v=1,i=1;AAAA",
            "a=p,i=1,p=1,C=1",
            "a=p,i=1,p=2,P=1,Q=1",
            "a=p,i=1,p=3,P=1,Q=2",
        ] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(3, t.kitty_images.placements.len());

        // Deleting the middle placement takes the grandchild with it but
        // leaves the root.
        {
            let cmd = parse("a=d,d=i,i=1,p=2");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        assert_eq!(1, t.kitty_images.placements.len());
        assert!(t.kitty_images.placements.contains_key(&placement_key(1, 1)));

        // Deleting the root removes the remaining placement, and the image
        // itself is retained (lowercase delete).
        {
            let cmd = parse("a=d,d=i,i=1,p=1");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        assert_eq!(0, t.kitty_images.placements.len());
        assert!(t.kitty_images.image_by_id(1).is_some());
    }

    #[test]
    fn kittygfx_retransmitting_parent_image_deletes_relative_placements() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Image 2's placement is relative to image 1's placement.
        for input in [
            "a=t,f=24,s=1,v=1,i=1;AAAA",
            "a=t,f=24,s=1,v=1,i=2;AAAA",
            "a=p,i=1,p=1,C=1",
            "a=p,i=2,p=1,P=1,Q=1",
        ] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(2, t.kitty_images.placements.len());

        // Retransmitting image 1 removes its placements, which orphans and
        // removes image 2's placement too. Image 2 is left without any
        // placement so it is freed as well.
        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;AAAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(0, t.kitty_images.placements.len());
        assert!(t.kitty_images.image_by_id(2).is_none());
    }

    #[test]
    fn kittygfx_relative_placement_parent_fallback_picks_lowest_external_id() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        for input in [
            "a=t,f=24,s=1,v=1,i=1;AAAA",
            "a=t,f=24,s=1,v=1,i=2;AAAA",
            "a=p,i=1,p=7,C=1",
            "a=p,i=1,p=3,C=1",
            "a=p,i=2,P=1",
        ] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        let rel = t
            .kitty_images
            .placements
            .iter()
            .find_map(|(key, p)| {
                if key.image_id != 2 {
                    return None;
                }
                match p.location {
                    Location::Relative(rel) => Some(rel),
                    _ => None,
                }
            })
            .expect("relative placement not found");
        assert_eq!(placement_key(1, 3), rel.parent);
    }

    #[test]
    fn kittygfx_placements_created_after_a_full_reset_are_retained() {
        // Regression test: Screen.reset reuses the cursor's tracked pin but
        // PageList.reset marked it garbage. Placements copy the cursor pin, so
        // every placement created after a reset was born garbage and silently
        // swept by the next placement command.
        let mut t = screen(80, 24);
        let m = metrics(80, 24);

        t.reset();

        for input in [
            "a=t,f=24,s=1,v=1,i=1;AAAA",
            "a=p,i=1,p=1,C=1",
            "a=p,i=1,p=2,C=1",
            "a=p,i=1,p=3,P=1,Q=2",
        ] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(3, t.kitty_images.placements.len());
    }

    #[test]
    fn kittygfx_relative_placement_with_pruned_parent_is_enoparent() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        for input in ["a=t,f=24,s=1,v=1,i=1;AAAA", "a=p,i=1,p=1,C=1"] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // The parent's tracked content is pruned from history but the
        // placement hasn't been swept yet. The put must reap it and answer
        // ENOPARENT rather than storing an orphan against it.
        let parent = t
            .kitty_images
            .placements
            .get(&placement_key(1, 1))
            .copied()
            .unwrap();
        let Location::Pin(pin) = parent.location else {
            panic!("parent placement is not pin-backed");
        };
        t.pages.pin_mut(pin).garbage = true;

        {
            let cmd = parse("a=p,i=1,p=2,P=1,Q=1");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!("ENOPARENT: parent placement not found", resp.message);
        }
        assert_eq!(0, t.kitty_images.placements.len());
    }

    #[test]
    fn kittygfx_uppercase_delete_frees_image_of_cascaded_placements() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        for input in [
            "a=t,f=24,s=1,v=1,i=1;AAAA",
            "a=p,i=1,p=1,C=1",
            "a=p,i=1,p=2,P=1,Q=1",
        ] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // The uppercase delete only matches placement 1. The cascade removes
        // placement 2, leaving the image without placements, so the image must
        // be freed too.
        {
            let cmd = parse("a=d,d=I,i=1,p=1");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        assert_eq!(0, t.kitty_images.placements.len());
        assert!(t.kitty_images.image_by_id(1).is_none());
    }

    // Animation tests frequently start from a 1x1 RGB red image with id=1
    // ("/wAA" is FF0000). Composition converts images to RGBA, so after the
    // first frame command the base data is FF0000FF.

    #[test]
    fn kittygfx_animation_new_frame_with_default_gap_responds_with_frame_number() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Transmit a 1x1 RGB blue frame ("AAD/" is 0000FF).
        let cmd = parse("a=f,i=1,f=24,s=1,v=1;AAD/");
        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(resp.ok());
        assert_eq!(1, resp.id);
        assert_eq!(2, resp.frame);
        assert_eq!("\x1b_Gi=1,r=2;OK\x1b\\", response_string(&resp));

        let img = t.kitty_images.image_by_id(1).unwrap();
        assert_eq!(Format::Rgba, img.format);
        assert_eq!(&[255, 0, 0, 255], img.data.bytes().unwrap());

        let anim = img.animation.as_ref().unwrap();
        assert_eq!(2, anim.frame_count());
        assert_eq!(0, anim.root_gap_ms);
        assert_eq!(40, anim.frames[0].gap_ms);
        assert_eq!(&[0, 0, 255, 255], anim.frames[0].data.as_slice());

        // The displayed frame is still the root: render_data is the base.
        assert_eq!(&[255, 0, 0, 255], img.render_data().bytes().unwrap());

        // Frame bytes count against the storage total.
        assert_eq!(8, t.kitty_images.total_bytes);
    }

    #[test]
    fn kittygfx_animation_frame_gap_normalization_on_create() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        for input in [
            "a=f,i=1,f=24,s=1,v=1,z=100;AAD/",
            "a=f,i=1,f=24,s=1,v=1,z=-5;AAD/",
        ] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        let anim = t
            .kitty_images
            .image_by_id(1)
            .unwrap()
            .animation
            .as_ref()
            .unwrap();
        assert_eq!(100, anim.frames[0].gap_ms);
        assert_eq!(0, anim.frames[1].gap_ms);
    }

    #[test]
    fn kittygfx_animation_background_fill_and_offset_composition() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // 2x1 RGB white image ("////////" is FFFFFF FFFFFF).
        {
            let cmd = parse("a=t,f=24,s=2,v=1,i=1;////////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // New frame: 1x1 RGB white transmitted at x=1 over an opaque red
        // background (Y=4278190335 is 0xff0000ff, R in the MSB).
        {
            let cmd = parse("a=f,i=1,f=24,s=1,v=1,x=1,Y=4278190335;////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        let anim = t
            .kitty_images
            .image_by_id(1)
            .unwrap()
            .animation
            .as_ref()
            .unwrap();
        assert_eq!(
            &[255, 0, 0, 255, 255, 255, 255, 255],
            anim.frames[0].data.as_slice()
        );
    }

    #[test]
    fn kittygfx_animation_create_from_base_frame_with_overwrite() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Frame 2 based on the root (c=1) with a semi-transparent blue pixel
        // ("AAD/gA==" is 0000FF80) in overwrite mode: the source replaces the
        // canvas including alpha.
        {
            let cmd = parse("a=f,i=1,f=32,s=1,v=1,c=1,X=1;AAD/gA==");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(resp.ok());
        }

        let anim = t
            .kitty_images
            .image_by_id(1)
            .unwrap()
            .animation
            .as_ref()
            .unwrap();
        assert_eq!(&[0, 0, 255, 128], anim.frames[0].data.as_slice());
    }

    #[test]
    fn kittygfx_animation_alpha_blend_composes_over_base_frame() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Blend a fully opaque blue pixel over the root.
        {
            let cmd = parse("a=f,i=1,f=32,s=1,v=1,c=1;AAD//w==");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Blend a fully transparent pixel over the root: the canvas is
        // unchanged (still the red base).
        {
            let cmd = parse("a=f,i=1,f=32,s=1,v=1,c=1;AAD/AA==");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        let anim = t
            .kitty_images
            .image_by_id(1)
            .unwrap()
            .animation
            .as_ref()
            .unwrap();
        assert_eq!(&[0, 0, 255, 255], anim.frames[0].data.as_slice());
        assert_eq!(&[255, 0, 0, 255], anim.frames[1].data.as_slice());
    }

    #[test]
    fn kittygfx_animation_edit_root_frame_bumps_generation() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        let gen1 = t.kitty_images.image_by_id(1).unwrap().generation;

        // r=1 edits the root frame in place. The root is the displayed frame
        // so the image generation must change.
        let cmd = parse("a=f,i=1,f=24,s=1,v=1,r=1;AAD/");
        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(resp.ok());
        assert_eq!(1, resp.frame);

        let img = t.kitty_images.image_by_id(1).unwrap();
        assert_eq!(&[0, 0, 255, 255], img.data.bytes().unwrap());
        assert!(img.generation > gen1);
    }

    #[test]
    fn kittygfx_animation_edit_frame_gap_without_data_change() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Create frame 2, then edit it with z=-1: gap becomes gapless.
        // Editing with z=0 leaves the gap unchanged (no 40ms default).
        {
            let cmd = parse("a=f,i=1,f=24,s=1,v=1,z=77;AAD/");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        {
            let cmd = parse("a=f,i=1,f=24,s=1,v=1,r=2;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(
            77,
            t.kitty_images
                .image_by_id(1)
                .unwrap()
                .animation
                .as_ref()
                .unwrap()
                .frames[0]
                .gap_ms
        );

        {
            let cmd = parse("a=f,i=1,f=24,s=1,v=1,r=2,z=-1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(
            0,
            t.kitty_images
                .image_by_id(1)
                .unwrap()
                .animation
                .as_ref()
                .unwrap()
                .frames[0]
                .gap_ms
        );
    }

    #[test]
    fn kittygfx_animation_frame_errors() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        let cases = [
            // Unknown image.
            ("a=f,i=9,f=24,s=1,v=1;AAD/", "ENOENT: image not found"),
            // Frame bigger than the image.
            (
                "a=f,i=1,f=24,s=2,v=1;////////",
                "EINVAL: frame dimensions exceed image",
            ),
            // Nonexistent base frame.
            (
                "a=f,i=1,f=24,s=1,v=1,c=5;AAD/",
                "EINVAL: base frame not found",
            ),
            // Insufficient data for the declared rectangle.
            ("a=f,i=1,f=24,s=1,v=1;AA==", "ENODATA: insufficient data"),
        ];
        for (input, message) in cases {
            let cmd = parse(input);
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!(message, resp.message);
        }

        // None of the failures may have created a frame.
        let img = t.kitty_images.image_by_id(1).unwrap();
        if let Some(anim) = img.animation.as_ref() {
            assert_eq!(0, anim.frames.len());
        }
    }

    #[test]
    fn kittygfx_animation_excess_frame_data_is_truncated() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Six bytes for a 1x1 RGB frame: Kitty tolerates the excess.
        let cmd = parse("a=f,i=1,f=24,s=1,v=1;AAD/////");
        assert!(exec(&mut t, &m, &cmd).unwrap().ok());

        let anim = t
            .kitty_images
            .image_by_id(1)
            .unwrap()
            .animation
            .as_ref()
            .unwrap();
        assert_eq!(&[0, 0, 255, 255], anim.frames[0].data.as_slice());
    }

    #[test]
    fn kittygfx_animation_chunked_frame_transmission() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // 2x1 RGB white image.
        {
            let cmd = parse("a=t,f=24,s=2,v=1,i=1;////////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Transmit a 2x1 frame in two chunks of one pixel each. The chunks
        // repeat a=f per the protocol. No response until the final chunk.
        {
            let cmd = parse("a=f,i=1,f=24,s=2,v=1,z=60,m=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        assert!(t.kitty_images.loading.is_some());
        {
            let cmd = parse("a=f,m=0;AAD/");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(resp.ok());
            assert_eq!(1, resp.id);
            assert_eq!(2, resp.frame);
        }
        assert!(t.kitty_images.loading.is_none());

        let anim = t
            .kitty_images
            .image_by_id(1)
            .unwrap()
            .animation
            .as_ref()
            .unwrap();
        assert_eq!(60, anim.frames[0].gap_ms);
        assert_eq!(
            &[255, 0, 0, 255, 0, 0, 255, 255],
            anim.frames[0].data.as_slice()
        );
    }

    #[test]
    fn kittygfx_animation_chunked_frame_continuation_without_a_f() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=2,v=1,i=1;////////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // The spec requires chunks to repeat a=f, but a bare continuation
        // (which parses as a transmit action) must still continue the frame
        // load rather than turn into an image transmission.
        {
            let cmd = parse("a=f,i=1,f=24,s=2,v=1,m=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        {
            let cmd = parse("m=0;AAD/");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(resp.ok());
            assert_eq!(2, resp.frame);
        }

        let anim = t
            .kitty_images
            .image_by_id(1)
            .unwrap()
            .animation
            .as_ref()
            .unwrap();
        assert_eq!(1, anim.frames.len());
    }

    #[test]
    fn kittygfx_animation_non_direct_transmission_abandons_chunked_frame_load() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Allow file (t=f) transmissions and write a 2x1 green RGB frame.
        t.kitty_images.image_limits.file = true;
        let (_file, payload) = test_file_payload(&[0, 255, 0, 0, 255, 0]);

        // 2x1 RGB white image.
        {
            let cmd = parse("a=t,f=24,s=2,v=1,i=1;////////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Begin a chunked frame load.
        {
            let cmd = parse("a=f,i=1,f=24,s=2,v=1,m=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        assert!(t.kitty_images.loading.is_some());

        // A file transmission can't be a continuation chunk, so it abandons
        // the chunked frame and loads a new frame from the file instead.
        {
            let input = format!("a=f,t=f,i=1,f=24,s=2,v=1;{payload}");
            let cmd = parse(&input);
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(resp.ok());
            assert_eq!(2, resp.frame);
        }
        assert!(t.kitty_images.loading.is_none());

        let anim = t
            .kitty_images
            .image_by_id(1)
            .unwrap()
            .animation
            .as_ref()
            .unwrap();
        assert_eq!(1, anim.frames.len());
        assert_eq!(
            &[0, 255, 0, 255, 0, 255, 0, 255],
            anim.frames[0].data.as_slice()
        );
    }

    #[test]
    fn kittygfx_animation_control_command_sets_gap_current_state_and_loops() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        {
            let cmd = parse("a=f,i=1,f=24,s=1,v=1;AAD/");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        let gen1 = t.kitty_images.image_by_id(1).unwrap().generation;

        // One command can set several things: the root frame's gap (r=1,z=50),
        // the current frame (c=2), the state (s=3, running), and the loop count
        // (v=3, meaning two loops). Successful a=a commands never respond.
        let cmd = parse("a=a,i=1,r=1,z=50,c=2,s=3,v=3");
        assert!(exec(&mut t, &m, &cmd).is_none());

        let img = t.kitty_images.image_by_id(1).unwrap();
        let anim = img.animation.as_ref().unwrap();
        assert_eq!(50, anim.root_gap_ms);
        assert_eq!(1, anim.current_index);
        assert_eq!(State::Running, anim.state);
        assert_eq!(2, anim.max_loops);

        // Changing the current frame changes the displayed content.
        assert!(img.generation > gen1);
        assert_eq!(&[0, 0, 255, 255], img.render_data().bytes().unwrap());
    }

    #[test]
    fn kittygfx_animation_control_command_ignores_invalid_values() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Out-of-range frame numbers and s values are silently ignored.
        let cmd = parse("a=a,i=1,r=9,z=50,c=9,s=7");
        assert!(exec(&mut t, &m, &cmd).is_none());

        let anim = t
            .kitty_images
            .image_by_id(1)
            .unwrap()
            .animation
            .as_ref()
            .unwrap();
        assert_eq!(0, anim.root_gap_ms);
        assert_eq!(0, anim.current_index);
        assert_eq!(State::Stopped, anim.state);
    }

    #[test]
    fn kittygfx_animation_control_command_missing_image_responds_enoent() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        let cmd = parse("a=a,i=9,s=3");
        let resp = exec(&mut t, &m, &cmd).unwrap();
        assert!(!resp.ok());
        assert_eq!("ENOENT: image not found", resp.message);
    }

    #[test]
    fn kittygfx_animation_compose_frames() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // 2x1 RGB image: red then blue ("/wAAAAD/" is FF0000 0000FF).
        {
            let cmd = parse("a=t,f=24,s=2,v=1,i=1;/wAAAAD/");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        // Frame 2 starts as a transparent canvas with a white pixel at x=0
        // ("////" is FFFFFF).
        {
            let cmd = parse("a=f,i=1,f=24,s=1,v=1;////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Compose the root's pixel at (1,0) onto frame 2 at (0,0): r=1 is the
        // source frame, c=2 the destination, X/Y the source offsets, x/y the
        // destination offsets.
        {
            let cmd = parse("a=c,i=1,r=1,c=2,w=1,h=1,X=1,x=0");
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(resp.ok());
            assert_eq!(0, resp.frame);
        }

        let anim = t
            .kitty_images
            .image_by_id(1)
            .unwrap()
            .animation
            .as_ref()
            .unwrap();
        assert_eq!(
            &[0, 0, 255, 255, 0, 0, 0, 0],
            anim.frames[0].data.as_slice()
        );
    }

    #[test]
    fn kittygfx_animation_compose_current_frame_bumps_generation() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // 2x1 RGB white image; the root frame is the displayed frame.
        {
            let cmd = parse("a=t,f=24,s=2,v=1,i=1;////////");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        let gen1 = t.kitty_images.image_by_id(1).unwrap().generation;

        // a=c works on images without animation state: both frames are the
        // root. Copy pixel 0 onto pixel 1.
        let cmd = parse("a=c,i=1,r=1,c=1,w=1,h=1,x=1");
        assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        assert!(t.kitty_images.image_by_id(1).unwrap().generation > gen1);
    }

    #[test]
    fn kittygfx_animation_compose_errors() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        let cases = [
            ("a=c,i=9,r=1,c=1", "ENOENT: image not found"),
            ("a=c,i=1,r=2,c=1", "ENOENT: source frame not found"),
            ("a=c,i=1,r=1,c=2", "ENOENT: destination frame not found"),
            // 1x1 image: any offset pushes the rect out of bounds.
            (
                "a=c,i=1,r=1,c=1,x=1",
                "EINVAL: destination rectangle out of bounds",
            ),
            (
                "a=c,i=1,r=1,c=1,X=1",
                "EINVAL: source rectangle out of bounds",
            ),
            // Same frame, same (whole-image) rect: overlap.
            (
                "a=c,i=1,r=1,c=1",
                "EINVAL: source and destination rectangles overlap",
            ),
        ];
        for (input, message) in cases {
            let cmd = parse(input);
            let resp = exec(&mut t, &m, &cmd).unwrap();
            assert!(!resp.ok());
            assert_eq!(message, resp.message);
        }
    }

    #[test]
    fn kittygfx_animation_delete_frame_promotes_root_and_fixes_current() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        // Frames 2 and 3: blue and white.
        for input in [
            "a=f,i=1,f=24,s=1,v=1,z=10;AAD/",
            "a=f,i=1,f=24,s=1,v=1,z=20;////",
        ] {
            let cmd = parse(input);
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        let total_before = t.kitty_images.total_bytes;

        // Delete the root frame (r omitted selects it): frame 2 becomes the
        // new root, including its gap. Deletes never respond.
        {
            let cmd = parse("a=d,d=f,i=1");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        {
            let img = t.kitty_images.image_by_id(1).unwrap();
            let anim = img.animation.as_ref().unwrap();
            assert_eq!(2, anim.frame_count());
            assert_eq!(10, anim.root_gap_ms);
            assert_eq!(&[0, 0, 255, 255], img.data.bytes().unwrap());
        }
        assert_eq!(total_before - 4, t.kitty_images.total_bytes);

        // Delete a frame number past the end: clamps to the last frame.
        {
            let cmd = parse("a=d,d=f,i=1,r=9");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        assert_eq!(
            1,
            t.kitty_images
                .image_by_id(1)
                .unwrap()
                .animation
                .as_ref()
                .unwrap()
                .frame_count()
        );
        assert_eq!(total_before - 8, t.kitty_images.total_bytes);

        // Down to one frame: d=f is now a no-op and the image survives.
        {
            let cmd = parse("a=d,d=f,i=1");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        assert!(t.kitty_images.image_by_id(1).is_some());
    }

    #[test]
    fn kittygfx_animation_uppercase_frame_delete_removes_non_animated_image() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        // Transmit and place: unlike d=I, an uppercase frame delete on a
        // non-animated image removes it even though it is placed.
        {
            let cmd = parse("a=T,f=24,s=1,v=1,i=1,C=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(1, t.kitty_images.placements.len());

        {
            let cmd = parse("a=d,d=F,i=1");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        assert!(t.kitty_images.image_by_id(1).is_none());
        assert_eq!(0, t.kitty_images.placements.len());
        assert_eq!(0, t.kitty_images.total_bytes);
    }

    #[test]
    fn kittygfx_animation_deleting_current_frame_refreshes_display() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        for input in [
            "a=f,i=1,f=24,s=1,v=1;AAD/",
            "a=f,i=1,f=24,s=1,v=1;////",
            "a=a,i=1,c=3",
        ] {
            let cmd = parse(input);
            let _ = exec(&mut t, &m, &cmd);
        }

        let gen1 = t.kitty_images.image_by_id(1).unwrap().generation;
        assert_eq!(
            2,
            t.kitty_images
                .image_by_id(1)
                .unwrap()
                .animation
                .as_ref()
                .unwrap()
                .current_index
        );

        // Deleting the last frame (the current one) clamps the index and
        // refreshes the display.
        {
            let cmd = parse("a=d,d=f,i=1,r=3");
            assert!(exec(&mut t, &m, &cmd).is_none());
        }
        let img = t.kitty_images.image_by_id(1).unwrap();
        assert_eq!(1, img.animation.as_ref().unwrap().current_index);
        assert!(img.generation > gen1);
        assert_eq!(&[0, 0, 255, 255], img.render_data().bytes().unwrap());
    }

    #[test]
    fn kittygfx_animation_retransmitting_base_image_resets_animation() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        {
            let cmd = parse("a=f,i=1,f=24,s=1,v=1;AAD/");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        assert_eq!(8, t.kitty_images.total_bytes);

        // Retransmit the base image: the animation is dropped and the frame
        // bytes are credited back.
        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        let img = t.kitty_images.image_by_id(1).unwrap();
        assert!(img.animation.is_none());
        assert_eq!(3, t.kitty_images.total_bytes);
    }

    #[test]
    fn kittygfx_animation_control_negative_gap_makes_frame_gapless() {
        let mut t = screen(5, 5);
        let m = metrics(5, 5);

        {
            let cmd = parse("a=t,f=24,s=1,v=1,i=1;/wAA");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }
        {
            let cmd = parse("a=f,i=1,f=24,s=1,v=1;AAD/");
            assert!(exec(&mut t, &m, &cmd).unwrap().ok());
        }

        let cmd = parse("a=a,i=1,r=2,z=-1");
        assert!(exec(&mut t, &m, &cmd).is_none());

        let img = t.kitty_images.image_by_id(1).unwrap();
        assert_eq!(0, img.animation.as_ref().unwrap().frames[0].gap_ms);
    }
}
