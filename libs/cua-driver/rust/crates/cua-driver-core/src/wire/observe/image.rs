// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The image boundary of desktop and window reads. Only an exported PNG
//! can be named by capture_id. Live input uses the session's coordinate
//! snapshot and never needs to publish a PNG to the capture registry.

use crate::{
    capture_runtime::CaptureTarget,
    desktop_state::{Dispatch, FrameSink},
    engine::observe::{
        window::{ImageSize, WindowRead},
        DesktopImage, DesktopObservation,
    },
    image_utils::{EncodedScreenshot, RgbaFrame, ScreenshotEncoding},
    os::{Effect, Os, Refusal, RefusalCode, WindowTarget},
    protocol::Content,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_contract::Platform;
use std::sync::{mpsc::SyncSender, Arc};

/// Do the expensive work before the final screen-lock check. Neither a
/// refused capture nor a failed registration can send its bytes to a caller.
enum Inline {
    Mcp(Content),
    Binary(SyncSender<EncodedScreenshot>, EncodedScreenshot),
}

impl Inline {
    fn prepare(image: EncodedScreenshot, register: bool) -> (Self, Option<Vec<u8>>) {
        if let Some(FrameSink::Binary(tx)) = Dispatch::frame_sink() {
            let png = register.then(|| image.bytes.clone());
            (Self::Binary(tx, image), png)
        } else {
            let content = image_content(image.encoding, STANDARD.encode(&image.bytes));
            (Self::Mcp(content), register.then_some(image.bytes))
        }
    }

    fn publish(self) -> Result<Content, Refusal> {
        match self {
            Self::Mcp(content) => Ok(content),
            Self::Binary(tx, image) => {
                let encoding = image.encoding;
                tx.try_send(image)
                    .map_err(|_| Refusal::failed("screenshot receiver unavailable"))?;
                Ok(image_content(encoding, String::new()))
            }
        }
    }
}

fn image_content(encoding: ScreenshotEncoding, data: String) -> Content {
    match encoding {
        ScreenshotEncoding::Png => Content::image_png(data),
        ScreenshotEncoding::Jpeg { .. } => Content::image_jpeg(data),
    }
}

/// Register the PNG a caller receives, so that an action can name it. `None`
/// where nothing keeps captures.
fn register<B: Os>(
    os: &B,
    session: Option<&str>,
    target: CaptureTarget,
    png: Vec<u8>,
    encoded: (u32, u32),
    native: (u32, u32),
    region: Option<crate::region::Region>,
) -> Result<Option<String>, Refusal> {
    let Some(captures) = os.captures() else {
        return Ok(None);
    };
    let id = captures.register_region(session, target, png, encoded, native, region);
    id.map(Some)
        .map_err(|error| Refusal::new(RefusalCode::CaptureUnavailable, error.to_string()))
}

pub(crate) fn desktop_output<B: Os>(
    os: &B,
    session: Option<&str>,
    access: &crate::capture_filter::CaptureAccess,
    prepared: (DesktopImage, RgbaFrame),
    file: Option<String>,
    observation_only: bool,
) -> Result<DesktopObservation, Refusal> {
    if let Some(FrameSink::Desktop(slot)) =
        Dispatch::frame_sink().filter(|_| observation_only && file.is_none())
    {
        access.verify()?;
        os.admit_capture()?;
        slot.try_send(Arc::new(prepared.1))
            .map_err(|_| Refusal::failed("desktop frame receiver unavailable"))?;
        return Ok(DesktopObservation {
            platform: B::PLATFORM,
            image: prepared.0,
            shown: None,
            file: None,
            capture_id: None,
            display_only: true,
        });
    }
    let region = prepared.0.region;
    let target = CaptureTarget::desktop(&prepared.0.display_id, prepared.0.origin);
    desktop_response(
        B::PLATFORM,
        prepared,
        file,
        observation_only,
        || {
            access.verify()?;
            os.admit_capture().map_err(Refusal::from)
        },
        |png, encoded, native| register(os, session, target, png, encoded, native, region),
    )
}

/// Deliver a desktop capture. `publish` registers it for `capture_id` actions
/// and takes the exact PNG the caller receives, so a JPEG or an
/// observation-only read skips it.
pub(crate) fn desktop_response(
    platform: Platform,
    (image, frame): (DesktopImage, RgbaFrame),
    file: Option<String>,
    observation_only: bool,
    admit: impl FnOnce() -> Result<(), Refusal>,
    publish: impl FnOnce(Vec<u8>, (u32, u32), (u32, u32)) -> Result<Option<String>, Refusal>,
) -> Result<DesktopObservation, Refusal> {
    let encoded = frame.encode_pixels(image.encoding)?;
    admit()?;
    let actionable = image.encoding == ScreenshotEncoding::Png && !observation_only;
    let (shown, png) = match &file {
        Some(path) => {
            std::fs::write(path, &encoded.bytes)
                .map_err(|e| Refusal::failed(format!("Desktop screenshot failed: {e}")))?;
            (None, actionable.then_some(encoded.bytes))
        }
        None => {
            let (shown, png) = Inline::prepare(encoded, actionable);
            (Some(shown), png)
        }
    };
    let capture_id = png
        .map(|bytes| publish(bytes, image.size, image.screen))
        .transpose()?
        .flatten();
    Ok(DesktopObservation {
        platform,
        image,
        shown: shown.map(Inline::publish).transpose()?,
        file,
        capture_id,
        display_only: observation_only,
    })
}

#[derive(Default)]
pub(crate) struct WindowOutput {
    pub content: Option<Content>,
    pub file: Option<String>,
    pub capture_id: Option<String>,
}

pub(crate) fn window_output<B: Os>(
    os: &B,
    read: &mut WindowRead,
    window: WindowTarget,
    image: RgbaFrame,
    size: ImageSize,
    region: Option<crate::region::Region>,
) -> Result<WindowOutput, Refusal> {
    if let Some(FrameSink::Window(slot)) =
        Dispatch::frame_sink().filter(|_| read.screenshot_out_file.is_none())
    {
        read.access
            .admit_window(os, window.pid.0, window.window.0)?;
        os.admit_capture()?;
        Dispatch::on_replay(|| {
            let os = os.clone();
            let access = read.access.clone();
            let session = read.call.session().map(str::to_owned);
            move || {
                !session
                    .as_deref()
                    .is_some_and(crate::session::is_session_ended)
                    && access
                        .admit_window(&os, window.pid.0, window.window.0)
                        .is_ok()
                    && os.admit_capture().is_ok()
            }
        });
        slot.try_send(Arc::new(image))
            .map_err(|_| Refusal::failed("window frame receiver unavailable"))?;
        return Ok(WindowOutput::default());
    }

    let encoding = read.encoding;
    let encoded = image.encode_pixels(encoding)?;
    let session = read.call.session();
    let ended = session.is_some_and(crate::session::is_session_ended);
    // The registry holds PNGs that actions may name, so not a JPEG, a preview
    // or the read of a session that is gone.
    let actionable = encoding == ScreenshotEncoding::Png && !read.view.observation_only && !ended;
    let (content, unsaved, png) = match read.screenshot_out_file.take() {
        Some(path) => {
            let png = actionable.then(|| encoded.bytes.clone());
            (None, Some((path, encoded.bytes)), png)
        }
        None => {
            let (content, png) = Inline::prepare(encoded, actionable);
            (Some(content), None, png)
        }
    };
    read.access
        .admit_window(os, window.pid.0, window.window.0)?;
    // Before any byte reaches the disk: the screen can lock at any moment.
    os.admit_capture()?;
    let (pid, window_id) = (window.pid.0, window.window.0);
    let target = CaptureTarget::Window { pid, window_id };
    let register = |png| {
        register(
            os,
            session,
            target,
            png,
            size.delivered,
            size.original,
            region,
        )
    };
    let capture_id = png.map(register).transpose()?.flatten();
    let file = match unsaved {
        Some((path, bytes)) => match std::fs::write(&path, bytes) {
            Ok(()) => Some(path),
            Err(error) => {
                let detail = format!("the image could not be written to {path}: {error}");
                let refusal = Refusal::new(RefusalCode::CaptureUnavailable, detail);
                return Err(refusal.effect(Effect::Failed));
            }
        },
        None => None,
    };
    Ok(WindowOutput {
        content: content.map(Inline::publish).transpose()?,
        file,
        capture_id,
    })
}
