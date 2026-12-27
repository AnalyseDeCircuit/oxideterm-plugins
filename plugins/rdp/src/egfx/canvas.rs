// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;
use ironrdp::pdu::geometry::ExclusiveRectangle;
use ironrdp_egfx::{
    avc444::Avc444Layout,
    external::{Desktop, ExternalDesktop, ExternalPicture},
};
use oxideterm_remote_desktop::{RemoteDesktopRect as Rect, RemoteDesktopSize as Size};
use oxideterm_video_decoder::{Canvas, Picture};
use std::{any::Any, sync::Arc};

#[derive(Debug)]
pub(super) struct Video(pub Picture);
struct Surface(Canvas);
impl std::fmt::Debug for Surface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Surface")
            .field("size", &self.0.size())
            .finish()
    }
}
pub(crate) fn desktop(d: &Desktop) -> Option<&Canvas> {
    (d.as_ref() as &dyn Any)
        .downcast_ref::<Surface>()
        .map(|s| &s.0)
}
fn size((width, height): (u16, u16)) -> Size {
    Size {
        width: width.into(),
        height: height.into(),
    }
}
fn rect(r: &ExclusiveRectangle) -> Option<Rect> {
    Some(Rect::new(
        r.left.into(),
        r.top.into(),
        r.right.checked_sub(r.left)?.into(),
        r.bottom.checked_sub(r.top)?.into(),
    ))
}

impl ExternalPicture for Video {
    fn size(&self) -> (u16, u16) {
        (self.0.width as _, self.0.height as _)
    }
    fn planes(&self) -> DecoderResult<Yuv420Frame> {
        PipelineDecoder::planes(self.0.read().map(Output::Picture))
    }
    fn paint(
        &self,
        previous: Option<&Desktop>,
        extent: (u16, u16),
        dest: &ExclusiveRectangle,
        regions: &[ExclusiveRectangle],
    ) -> Option<Desktop> {
        let size = size(extent);
        let full = Rect::new(0, 0, size.width, size.height);
        let picture = self.0.rdp();
        if (regions.is_empty() && rect(dest)? == full)
            || regions.iter().any(|r| rect(r) == Some(full))
        {
            return Some(Arc::new(Surface(Canvas::new(size, picture)?)));
        }
        let mut canvas = desktop(previous?)?.clone();
        if regions.is_empty() {
            if !canvas.video(rect(dest)?, 0, 0, picture) {
                return None;
            }
        } else {
            // Region coordinates refer to the decoded surface, not the
            // bounding rectangle. Gaps retain their previous source.
            for region in regions {
                let r = rect(region)?;
                if !canvas.video(r, r.x, r.y, picture.clone()) {
                    return None;
                }
            }
        }
        Some(Arc::new(Surface(canvas)))
    }
    fn pair(
        &self,
        other: &dyn ExternalPicture,
        extent: (u16, u16),
        layout: Avc444Layout,
    ) -> Option<Desktop> {
        let aux = (other as &dyn Any).downcast_ref::<Video>()?;
        let combined = self.0.paired(&aux.0, layout == Avc444Layout::V2)?;
        Some(Arc::new(Surface(Canvas::new(size(extent), combined)?)))
    }
}
impl ExternalDesktop for Surface {
    fn size(&self) -> (u16, u16) {
        (self.0.size().width as _, self.0.size().height as _)
    }
    fn read(&self, bgra: bool) -> DecoderResult<Vec<u8>> {
        self.0
            .pixels(bgra)
            .map_err(|_| DecoderError::msg("EGFX surface readback failed"))
    }
    fn fill(&self, r: &ExclusiveRectangle, [red, green, blue, a]: [u8; 4]) -> Option<Desktop> {
        let mut next = self.0.clone();
        next.fill(rect(r)?, [blue, green, red, a])
            .then(|| Arc::new(Surface(next)) as Desktop)
    }
    fn copy(&self, r: &ExclusiveRectangle, x: u16, y: u16) -> Option<Desktop> {
        let mut next = self.0.clone();
        let src = rect(r)?;
        next.copy(
            Rect::new(x.into(), y.into(), src.width, src.height),
            src.x,
            src.y,
        )
        .then(|| Arc::new(Surface(next)) as Desktop)
    }
    fn upload(&self, r: &ExclusiveRectangle, rgba: &[u8]) -> Option<Desktop> {
        let mut next = self.0.clone();
        let mut bgra = vec![0; rgba.len()];
        oxideterm_pixels::Transform::RgbaToOpaqueBgra.copy(rgba, &mut bgra);
        next.upload(rect(r)?, Arc::new(bgra))
            .then(|| Arc::new(Surface(next)) as Desktop)
    }
}
