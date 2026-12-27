// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use ironrdp_egfx::{
    client::{GraphicsPipelineClient, GraphicsPipelineHandler},
    decode::{H264Decoder, OpenH264Decoder},
    pdu::{CapabilitiesV8Flags, CapabilitiesV81Flags, CapabilitySet},
};

use super::remote_rdp_helper_graphics_diagnostics_enabled;

const OPENH264_LIBRARY_PATH_ENV: &str = "OXIDETERM_OPENH264_LIBRARY";

// ActiveStage owns surfaces, codec state, desktop composition and damage.
// Surface coordinates are not desktop coordinates. Pass only a displacement
// hint; the final desktop pixels must independently verify the operation.
pub(super) fn new_egfx_channel(
    scroll_hint: std::sync::Arc<std::sync::atomic::AtomicI32>,
) -> GraphicsPipelineClient {
    let path = std::env::var_os(OPENH264_LIBRARY_PATH_ENV);
    let make_decoder = move || -> Option<Box<dyn H264Decoder>> {
        let path = path.as_deref()?;
        OpenH264Decoder::from_library_path(std::path::Path::new(path))
            .map(|decoder| Box::new(decoder) as Box<dyn H264Decoder>)
            .map_err(|error| {
                if remote_rdp_helper_graphics_diagnostics_enabled() {
                    eprintln!("[oxideterm:rdp-helper-capabilities] OpenH264 unavailable: {error}");
                }
            })
            .ok()
    };
    let decoder = make_decoder();
    let handler = OxideTermGraphicsPipelineHandler {
        h264_available: decoder.is_some(),
        scroll_hint,
    };
    GraphicsPipelineClient::new(Box::new(handler), decoder)
        .with_h264_decoder_factory(Box::new(make_decoder))
}

struct OxideTermGraphicsPipelineHandler {
    scroll_hint: std::sync::Arc<std::sync::atomic::AtomicI32>,
    h264_available: bool,
}

impl GraphicsPipelineHandler for OxideTermGraphicsPipelineHandler {
    fn on_surface_to_surface(&mut self, pdu: &ironrdp_egfx::pdu::SurfaceToSurfacePdu) {
        if pdu.source_surface_id == pdu.destination_surface_id
            && let [dst] = pdu.destination_points.as_slice()
            && dst.x == pdu.source_rectangle.left
        {
            self.scroll_hint.store(
                i32::from(pdu.source_rectangle.top) - i32::from(dst.y),
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    fn capabilities(&self) -> Vec<CapabilitySet> {
        let mut capabilities = Vec::with_capacity(2);
        if self.h264_available {
            let flags = ironrdp_egfx::pdu::CapabilitiesV10Flags::SMALL_CACHE;
            capabilities.push(CapabilitySet::V10_2 { flags });
            capabilities.push(CapabilitySet::V10 { flags });
            capabilities.push(CapabilitySet::V8_1 {
                flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
            });
        }
        capabilities.push(CapabilitySet::V8 {
            flags: CapabilitiesV8Flags::SMALL_CACHE,
        });
        capabilities
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handler_advertises_avc420_only_when_decoder_is_available() {
        for (h264_available, expected) in [
            (
                false,
                vec![CapabilitySet::V8 {
                    flags: CapabilitiesV8Flags::SMALL_CACHE,
                }],
            ),
            (
                true,
                vec![
                    CapabilitySet::V10_2 {
                        flags: ironrdp_egfx::pdu::CapabilitiesV10Flags::SMALL_CACHE,
                    },
                    CapabilitySet::V10 {
                        flags: ironrdp_egfx::pdu::CapabilitiesV10Flags::SMALL_CACHE,
                    },
                    CapabilitySet::V8_1 {
                        flags: CapabilitiesV81Flags::AVC420_ENABLED
                            | CapabilitiesV81Flags::SMALL_CACHE,
                    },
                    CapabilitySet::V8 {
                        flags: CapabilitiesV8Flags::SMALL_CACHE,
                    },
                ],
            ),
        ] {
            let handler = OxideTermGraphicsPipelineHandler {
                h264_available,
                scroll_hint: Default::default(),
            };
            assert_eq!(
                handler.capabilities(),
                expected,
                "h264_available: {h264_available}"
            );
        }
    }
}
