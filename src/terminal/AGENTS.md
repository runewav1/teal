# Terminal Core

Guidance for the terminal state machine in this directory. Ghostty's
`src/terminal/*.zig` is the reference; module docs record intentional
divergences.

## Printing Fast Path

`Terminal::print_slice` and `Terminal::print_slice_ascii` batch printable
ASCII, and `Screen::write_narrow_run` is the row-level writer. The scalar
`Terminal::print` path remains the reference implementation: every fast-path
change must keep the ghostty-derived `printSlice` differential tests equal to
it, cell for cell, including refcounts and row flags.

- Eligibility is read once per slice in `Terminal::can_print_fast`: main
  status display, insert off, wraparound on, full-width margins, no single
  shift, and a GL charset that leaves ASCII unchanged (UTF-8 or ASCII).
- The run writer stops before any cell that needs `write_cell`'s cleanup:
  wide bases, spacer heads/tails, graphemes, and existing hyperlinks. It also
  stops when the page's hyperlink map is full so the scalar path can grow the
  page.
- Cells already in the cursor's style take a branch-free store loop with no
  refcount work. A contiguous run of cells with the same other style moves its
  references in one `release_multiple`/`use_multiple` pair; hyperlink entries
  and references are added once per run with `set_hyperlink_run`.
- `0x7F` (DEL) is excluded from the batched range even though the stream's
  SIMD scanner treats it as printable. `Screen` takes its width from the
  Unicode table, where DEL is zero width and attaches to the previous cell.
- Wrapping, pending wrap, scrolling regions, and page re-interning of style
  and hyperlink IDs are handled per row by calling `Terminal::print_wrap` and
  re-reading cursor state. Do not hoist those reads across a wrap.
- `write_narrow_run` must not move the cursor; the caller advances it once
  per row chunk with `cursor_right`, or sets `pending_wrap` at the edge.

## Cell Access and Aliasing

Page data is a raw allocation, so safe entry points must enforce their bounds
in release builds too, not just with `debug_assert!`.

- `Screen::write_narrow_run` clamps its count to the row in release. It is a
  safe `pub fn`; never rely on the caller having matched `Terminal::cols`.
- Prefer `Page::get_cells_at(y)` for reads and `Page::cells_mut(y)` for
  writes. Both bounds-check the row and tie the slice to the page borrow.
- When a caller must write cells and use the page's style or hyperlink sets at
  the same time, take `Page::cells_ptr_mut(y)` and pass the raw cell pointer.
  Do not fabricate a `&mut [Cell]` from a shared `&[Cell]`: that aliases the
  shared reference and is UB under Stacked Borrows.
- `hyperlink::SetContext` carries the page base pointer and a pointer to the
  page's string allocator, not a `*mut Page`. It must be able to free a dead
  entry without materializing a second `&mut Page` while its caller holds one.
- `Terminal::rect_xt_checksum` takes `&mut self`; restoring a compressed page
  while walking pinned cells needs exclusive access.

## Testing

- `MINA_SIMD=0` selects scalar ASCII, APC, OSC, and continuation scans,
  bytewise UTF-8 decoding, and scalar Base64 for differential tests and
  release benchmarks.
- `cargo test --lib print_slice` covers the ported Ghostty `printSlice` and
  `printSliceAscii` tests, including the differential fuzz against `print`.
- Keep a release throughput harness outside the repository when tuning. A
  timing change must show up in MiB/s through `Stream::next_slice` with a real
  `Terminal`, not a microbenchmark of the row writer alone.
