// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;
use oxideterm_remote_desktop::graphics::Draw;

fn destination(r: RfbRect) -> RemoteDesktopRect {
    RemoteDesktopRect::new(r.x.into(), r.y.into(), r.width.into(), r.height.into())
}

impl VncFramebuffer {
    pub(super) fn fill_rect(&mut self, rect: RfbRect, bgra: [u8; 4]) -> Option<RfbRect> {
        let rect = self.clipped_rect(rect)?;
        let size = RemoteDesktopSize {
            width: self.width,
            height: self.height,
        };
        Draw::SolidFill { bgra }
            .apply(&mut self.bgra, size, destination(rect))
            .then_some(rect)
    }

    pub(super) fn apply_for_host(
        &mut self,
        enabled: bool,
        event: VncServerEvent,
        base: bool,
    ) -> Result<Option<VncFramebufferChange>, String> {
        use VncServerEvent::*;
        let Batch(events) = event else {
            return self.try_apply(event, base);
        };
        // A layout change or excessive fan-out needs the authoritative pixel path.
        if base
            || !enabled
            || !events
                .iter()
                .any(|e| matches!(e, CopyRect { .. } | SolidFill(..)))
            || events
                .iter()
                .any(|e| matches!(e, SetResolution { .. } | ExtendedDesktopSize(_) | Batch(_)))
        {
            return self.try_apply(Batch(events), base);
        }
        let size = RemoteDesktopSize {
            width: self.width,
            height: self.height,
        };
        let mut updates = Vec::new();
        let mut work = 0u64;
        for event in events {
            let update = match event {
                CopyRect { dst, src_x, src_y } => {
                    let Some(r) = self.copy_rect(dst, src_x, src_y) else {
                        continue;
                    };
                    Draw::CopyRect {
                        x: src_x.into(),
                        y: src_y.into(),
                    }
                    .update(size, destination(r))
                }
                SolidFill(r, bgra) => {
                    let Some(r) = self.fill_rect(r, bgra) else {
                        continue;
                    };
                    Draw::SolidFill { bgra }.update(size, destination(r))
                }
                image @ (RawImage(..) | OpaqueImage(..)) => {
                    let Some((r, bytes)) = self.draw_rect(image) else {
                        continue;
                    };
                    match bytes {
                        Some(bytes) => self.frame_update_from_bytes(r, bytes),
                        None => self.frame_update(r).ok_or("Invalid clipped upload")?,
                    }
                }
                _ => continue,
            };
            work += u64::from(update.rect.width) * u64::from(update.rect.height);
            updates.push(update);
        }
        if updates.is_empty() {
            return Ok(None);
        }
        if updates.len() > oxideterm_remote_desktop::REMOTE_DESKTOP_MAX_FRAME_UPDATE_BATCH_REGIONS
            || work > u64::from(self.width) * u64::from(self.height) * 4
        {
            return Ok(Some(VncFramebufferChange::Full));
        }
        Ok(Some(VncFramebufferChange::Updates(updates)))
    }
}
