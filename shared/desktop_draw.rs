// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use oxideterm_remote_desktop::{
    RemoteDesktopFrameFormat as Format, RemoteDesktopFrameUpdate as Update,
    RemoteDesktopFrameUpdateBatch as Batch, RemoteDesktopHelperEvent as Event,
    RemoteDesktopRect as Rect, RemoteDesktopSize as Size, graphics::Draw,
};

/// A tightly bounded view into a decoded image or a single display, never the IPC mapping.
#[derive(Clone, Copy)]
pub(crate) struct Rows<'a> {
    bytes: &'a [u8],
    stride: usize,
    width: usize,
    height: usize,
}

impl<'a> Rows<'a> {
    pub(crate) fn new(bytes: &'a [u8], pitch: u32, rect: Rect) -> Option<Self> {
        let stride = usize::try_from(pitch).ok()?.checked_mul(4)?;
        let height = bytes.len().checked_div(stride)?;
        if !rect.fits_in(Size {
            width: pitch,
            height: u32::try_from(height).ok()?,
        }) {
            return None;
        }
        let offset = rect.y as usize * stride + rect.x as usize * 4;
        Some(Self {
            bytes: &bytes[offset..],
            stride,
            width: rect.width as usize * 4,
            height: rect.height as usize,
        })
    }

    fn row(self, y: usize) -> &'a [u8] {
        &self.bytes[y * self.stride..y * self.stride + self.width]
    }

    pub(crate) fn solid(self) -> Option<Draw> {
        let first = self.row(0);
        let mut bgra: [u8; 4] = first[..4].try_into().ok()?;
        if first[4..] != first[..first.len() - 4] || !(1..self.height).all(|y| self.row(y) == first)
        {
            return None;
        }
        bgra[3] = 255;
        Some(Draw::SolidFill { bgra })
    }

    /// A protocol hint or sampled position is never proof of a scroll. Verify every
    /// retained byte before emitting a copy, then upload only the newly exposed strip.
    pub(crate) fn scroll(
        self,
        prior: Self,
        size: Size,
        rect: Rect,
        hint: Option<i32>,
    ) -> Option<Event> {
        if self.height != prior.height
            || self.width != prior.width
            || self.height < 4
            || self.width * self.height < 16384
            || !rect.fits_in(size)
        {
            return None;
        }
        let mut attempts = 0;
        let limit = if hint.is_some() {
            0
        } else {
            (self.height / 2).min(256) as i32
        };
        let candidates = hint.into_iter().chain((1..=limit).flat_map(|i| [i, -i]));
        for delta in candidates {
            let shift = delta.unsigned_abs() as usize;
            if shift == 0 || shift >= self.height {
                continue;
            }
            let (src, dst, edge) = if delta > 0 {
                (shift, 0, self.height - shift)
            } else {
                (0, shift, 0)
            };
            let rows = self.height - shift;
            if ![0, rows / 2, rows - 1].into_iter().all(|i| {
                let x = (self.width / 2) & !3;
                self.row(dst + i)[x..x + 4] == prior.row(src + i)[x..x + 4]
            }) {
                continue;
            }
            if ![0, rows / 2, rows - 1]
                .into_iter()
                .all(|i| self.row(dst + i) == prior.row(src + i))
            {
                continue;
            }
            if !(0..rows).all(|i| self.row(dst + i) == prior.row(src + i)) {
                attempts += 1;
                if attempts == 2 {
                    break;
                }
                continue;
            }
            let copy = Draw::CopyRect {
                x: rect.x,
                y: rect.y + src as u32,
            }
            .update(
                size,
                Rect {
                    y: rect.y + dst as u32,
                    height: rows as u32,
                    ..rect
                },
            );
            let mut pixels = Vec::with_capacity(shift * self.width);
            for y in edge..edge + shift {
                pixels.extend_from_slice(self.row(y));
            }
            let strip = Update::new(
                size,
                Rect {
                    y: rect.y + edge as u32,
                    height: shift as u32,
                    ..rect
                },
                Format::Bgra8,
                pixels,
            );
            return Some(Event::FrameUpdateBatch {
                batch: Batch::new(vec![copy, strip]),
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_scroll_moves_only_matching_rows_and_preserves_display_offset() {
        let old = (0..64u8)
            .flat_map(|y| [y, 0, 0, 255].repeat(64))
            .collect::<Vec<_>>();
        let mut new = old[256..].to_vec();
        new.extend_from_slice(&[88, 0, 0, 255].repeat(64));
        let size = Size {
            width: 160,
            height: 120,
        };
        let local = Rect::new(0, 0, 64, 64);
        let dest = Rect::new(80, 5, 64, 64);
        let prior = Rows::new(&old, 64, local).unwrap();
        for hint in [None, Some(1)] {
            let Event::FrameUpdateBatch { batch } = Rows::new(&new, 64, local)
                .unwrap()
                .scroll(prior, size, dest, hint)
                .unwrap()
            else {
                panic!()
            };
            assert_eq!(batch.updates[0].rect, Rect::new(80, 5, 64, 63));
            assert_eq!(batch.updates[0].draw, Some(Draw::CopyRect { x: 80, y: 6 }));
            assert_eq!(batch.updates[1].rect, Rect::new(80, 68, 64, 1));
            assert_eq!(batch.updates[1].bytes, [88, 0, 0, 255].repeat(64));
            assert_eq!(batch.byte_len(), 256);
        }
        new[7 * 256 + 12] = 99;
        assert!(
            Rows::new(&new, 64, local)
                .unwrap()
                .scroll(prior, size, dest, Some(1))
                .is_none()
        );
    }
}
