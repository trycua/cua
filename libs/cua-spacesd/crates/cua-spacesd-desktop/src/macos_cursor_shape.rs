// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS probe for [`cua_driver_core::cursor_shape`].
//!
//! Ported from the pinned cua-driver revision rcdp used before it moved into
//! this repo (`platform-macos::cursor::shape`). The in-repo `platform-macos`
//! does not carry the probe, so the provider installs it itself, right after
//! building the platform tool registry. Semantics are unchanged: the
//! vocabulary and dispatch live in `cua-driver-core`; this file only reads
//! AppKit's current system cursor and classifies it.
//!
//! ## How the classification works, and why it is not pointer equality
//!
//! `+[NSCursor currentSystemCursor]` builds a *new* `NSCursor` describing
//! whatever the Window Server is drawing. The standard cursors
//! (`+[NSCursor IBeamCursor]` and friends) are cached singletons. So the
//! obvious `currentSystemCursor == IBeamCursor` pointer test is always false
//! and would silently report `Default` for every shape — the exact
//! "check that cannot fail" trap. There is a unit test below pinning that.
//!
//! Instead each standard cursor is fingerprinted once by its hot spot and its
//! image's TIFF bytes, and the current cursor is matched against that table.
//! An unmatched cursor is reported as `Custom` with its own PNG, so a bespoke
//! application cursor still reaches the viewer rather than degrading to an
//! arrow.

use std::collections::HashMap;
use std::sync::OnceLock;

use cua_driver_core::cursor_shape::{ResizeAxis, SystemCursorShape};
use objc2::rc::{autoreleasepool, Retained};
use objc2_app_kit::NSCursor;
use objc2_foundation::NSData;

/// A cursor's identity: hot spot rounded to whole pixels plus a hash of its
/// image bytes. Two cursors with the same fingerprint are the same cursor.
type Fingerprint = (i64, i64, u64);

fn hash_bytes(bytes: &[u8]) -> u64 {
    // FNV-1a. The table is tiny and built once; a cryptographic hash would be
    // pointless here and a collision only mislabels one cursor.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Fetch one standard cursor, or `None` if AppKit will not supply it.
///
/// `+[NSCursor currentSystemCursor]` reads Window Server state and works
/// early, but the standard singletons (`arrowCursor` and friends) stay NULL
/// until an `NSApplication` exists -- the two are NOT equivalent, and gating
/// the singletons on `currentSystemCursor` aborts the process. objc2's
/// generated accessors `expect()` non-NULL, so this goes through a raw
/// `msg_send!` and null-checks the result itself.
macro_rules! standard_cursor {
    ($selector:ident) => {{
        let raw: *mut objc2::runtime::AnyObject =
            unsafe { objc2::msg_send![objc2::class!(NSCursor), $selector] };
        if raw.is_null() {
            None
        } else {
            unsafe { Retained::retain(raw.cast::<NSCursor>()) }
        }
    }};
}

/// True when AppKit will hand out the standard cursor singletons, which is
/// what the fingerprint table is built from.
pub fn appkit_cursors_available() -> bool {
    standard_cursor!(arrowCursor).is_some()
}

fn tiff_bytes(cursor: &NSCursor) -> Option<Vec<u8>> {
    unsafe {
        let image = cursor.image();
        let data: Option<Retained<NSData>> = objc2::msg_send_id![&*image, TIFFRepresentation];
        data.map(|data| data.bytes().to_vec())
    }
}

fn fingerprint(cursor: &NSCursor) -> Option<Fingerprint> {
    let bytes = tiff_bytes(cursor)?;
    let spot = unsafe { cursor.hotSpot() };
    Some((
        spot.x.round() as i64,
        spot.y.round() as i64,
        hash_bytes(&bytes),
    ))
}

/// The standard-cursor fingerprint table, built once AppKit supplies the
/// cursors; `None` until then. A table read too early is not kept: it is empty,
/// and would leave every later cursor unknown.
///
/// Built from AppKit's own accessors rather than from hardcoded bytes, so it
/// tracks whatever the running OS version actually draws (cursor artwork has
/// changed across releases) and across accessibility cursor-size settings, as
/// long as the size does not change mid-process.
fn standard_table() -> Option<&'static CursorTable> {
    static TABLE: OnceLock<CursorTable> = OnceLock::new();
    table_once_ready(&TABLE, build_standard_table)
}

type CursorTable = HashMap<Fingerprint, SystemCursorShape>;

fn table_once_ready(
    kept: &OnceLock<CursorTable>,
    build: impl FnOnce() -> CursorTable,
) -> Option<&CursorTable> {
    if kept.get().is_none() {
        let table = build();
        if table.is_empty() {
            return None;
        }
        let _ = kept.set(table);
    }
    kept.get()
}

fn build_standard_table() -> CursorTable {
    let mut table = HashMap::new();
    // Each entry: an AppKit accessor and the neutral shape it means.
    // `resizeUpDown`/`resizeLeftRight` are the portable resize cursors;
    // the diagonal ones are not public API on macOS, so a window-corner
    // resize falls through to `Custom` and still renders correctly.
    // Nothing to fingerprint until AppKit is up.
    if !appkit_cursors_available() {
        return table;
    }
    let entries: Vec<(Option<Retained<NSCursor>>, SystemCursorShape)> = vec![
        (standard_cursor!(arrowCursor), SystemCursorShape::Default),
        (standard_cursor!(IBeamCursor), SystemCursorShape::Text),
        (
            standard_cursor!(IBeamCursorForVerticalLayout),
            SystemCursorShape::VerticalText,
        ),
        (
            standard_cursor!(pointingHandCursor),
            SystemCursorShape::Pointer,
        ),
        (standard_cursor!(openHandCursor), SystemCursorShape::Grab),
        (
            standard_cursor!(closedHandCursor),
            SystemCursorShape::Grabbing,
        ),
        (
            standard_cursor!(crosshairCursor),
            SystemCursorShape::Crosshair,
        ),
        (
            standard_cursor!(operationNotAllowedCursor),
            SystemCursorShape::NotAllowed,
        ),
        (
            standard_cursor!(resizeUpDownCursor),
            SystemCursorShape::Resize(ResizeAxis::NorthSouth),
        ),
        (
            standard_cursor!(resizeLeftRightCursor),
            SystemCursorShape::Resize(ResizeAxis::EastWest),
        ),
        (
            standard_cursor!(resizeUpCursor),
            SystemCursorShape::Resize(ResizeAxis::NorthSouth),
        ),
        (
            standard_cursor!(resizeDownCursor),
            SystemCursorShape::Resize(ResizeAxis::NorthSouth),
        ),
        (
            standard_cursor!(resizeLeftCursor),
            SystemCursorShape::Resize(ResizeAxis::EastWest),
        ),
        (
            standard_cursor!(resizeRightCursor),
            SystemCursorShape::Resize(ResizeAxis::EastWest),
        ),
    ];
    for (cursor, shape) in entries {
        let Some(cursor) = cursor else { continue };
        if let Some(print) = fingerprint(&cursor) {
            // First writer wins: `resizeUpCursor` and `resizeDownCursor`
            // can share artwork with `resizeUpDownCursor`, and they all
            // mean the same neutral shape anyway.
            table.entry(print).or_insert(shape);
        }
    }
    table
}

/// Read the shape the Window Server is currently drawing.
pub fn current_shape() -> SystemCursorShape {
    // Called from plain threads, which have no pool: without one, every read
    // leaks the image data AppKit autoreleases.
    autoreleasepool(|_| read_shape())
}

fn read_shape() -> SystemCursorShape {
    let Some(cursor) = (unsafe { NSCursor::currentSystemCursor() }) else {
        // No Window Server session, or AppKit declined to describe the
        // cursor. "I cannot tell" -- not "it is an arrow".
        return SystemCursorShape::Unknown;
    };
    let Some(print) = fingerprint(&cursor) else {
        return SystemCursorShape::Unknown;
    };
    let Some(table) = standard_table() else {
        // AppKit is not up yet, or fingerprinting failed wholesale. Reporting
        // Custom for every cursor here would look like it worked while being
        // useless, so say Unknown.
        return SystemCursorShape::Unknown;
    };
    if let Some(shape) = table.get(&print) {
        return shape.clone();
    }
    // An application-specific cursor. Ship its pixels so the viewer can draw
    // the real thing instead of falling back to an arrow.
    match custom_shape(&cursor) {
        Some(shape) => shape,
        None => SystemCursorShape::Unknown,
    }
}

fn custom_shape(cursor: &NSCursor) -> Option<SystemCursorShape> {
    unsafe {
        let image = cursor.image();
        // Either is nil for an image AppKit cannot render as a bitmap.
        let tiff: Option<Retained<NSData>> = objc2::msg_send_id![&*image, TIFFRepresentation];
        let tiff = tiff?;
        // NSBitmapImageRep -> PNG. NSBitmapImageFileTypePNG = 4.
        let rep: Option<Retained<objc2::runtime::AnyObject>> = objc2::msg_send_id![
            objc2::class!(NSBitmapImageRep),
            imageRepWithData: &*tiff
        ];
        let rep = rep?;
        let empty: Retained<objc2_foundation::NSDictionary> =
            objc2::msg_send_id![objc2::class!(NSDictionary), dictionary];
        let png: Option<Retained<NSData>> = objc2::msg_send_id![
            &*rep,
            representationUsingType: 4usize,
            properties: &*empty
        ];
        let png = png?.bytes().to_vec();
        let spot = cursor.hotSpot();
        let size = image.size();
        let pixels_wide: i64 = objc2::msg_send![&*rep, pixelsWide];
        // Device pixels per point. `size` is in points; `pixelsWide` is the
        // backing store, so their ratio is the cursor's scale.
        let scale = if size.width > 0.0 {
            pixels_wide as f64 / size.width
        } else {
            1.0
        };
        Some(SystemCursorShape::Custom {
            png,
            hotspot_x: spot.x * scale,
            hotspot_y: spot.y * scale,
            scale,
        })
    }
}

/// Install this adapter as the process-wide probe.
pub fn install() {
    cua_driver_core::cursor_shape::set_cursor_shape_probe(current_shape);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AppKit's cursor class methods return NULL until an `NSApplication`
    /// exists. Rust's test harness runs each test on a spawned thread with no
    /// AppKit, so the classification tests below cannot run here -- they are
    /// proven in-guest against the real daemon instead (see the commit
    /// message). What IS provable here, and what actually regressed during
    /// development, is that the probe DEGRADES rather than panics.
    ///
    /// This test is meaningful precisely because AppKit is unavailable: the
    /// first implementation used objc2's generated accessors, which `expect()`
    /// a non-NULL result, and this exact call aborted the process.
    #[test]
    fn probe_degrades_to_unknown_without_appkit() {
        if appkit_cursors_available() {
            // An AppKit-hosted runner: then the probe must return a real
            // answer rather than Unknown, which is the opposite assertion.
            assert_ne!(current_shape(), SystemCursorShape::Unknown);
            return;
        }
        assert_eq!(current_shape(), SystemCursorShape::Unknown);
        assert!(standard_table().is_none());
    }

    /// A probe that runs before AppKit is up must not decide for good that no
    /// cursor can be recognised.
    #[test]
    fn an_empty_cursor_table_is_built_again() {
        let kept = OnceLock::new();
        let full = || CursorTable::from([((0, 0, 1), SystemCursorShape::Default)]);
        assert!(table_once_ready(&kept, CursorTable::new).is_none());
        assert_eq!(table_once_ready(&kept, full), Some(&full()));
        assert_eq!(table_once_ready(&kept, || unreachable!()), Some(&full()));
    }

    /// The fingerprint must discriminate. Runs only where AppKit answers; it
    /// asserts nothing when it cannot, and `probe_degrades_to_unknown_without_appkit`
    /// is what covers that case.
    #[test]
    fn fingerprint_distinguishes_arrow_from_ibeam() {
        if !appkit_cursors_available() {
            return;
        }
        let (Some(arrow), Some(ibeam)) =
            (standard_cursor!(arrowCursor), standard_cursor!(IBeamCursor))
        else {
            return;
        };
        let arrow_print = fingerprint(&arrow).expect("arrow fingerprint");
        let ibeam_print = fingerprint(&ibeam).expect("ibeam fingerprint");
        assert_ne!(
            arrow_print, ibeam_print,
            "arrow and I-beam fingerprint identically; every shape would \
             collapse to one value"
        );
        assert_eq!(
            standard_table().unwrap().get(&arrow_print),
            Some(&SystemCursorShape::Default)
        );
        assert_eq!(
            standard_table().unwrap().get(&ibeam_print),
            Some(&SystemCursorShape::Text)
        );
    }
}
