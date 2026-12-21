//! The H.264 delivery state shared by the protocol plugins (Phase 3): the
//! encoder plus the even-dimensioned RGBA scratch buffer the encoder consumes.
//! Rebuilt whenever the desktop geometry changes, so the encoder and the
//! scratch always agree on dimensions. Both proto-rdp and proto-vnc encode
//! their decoded desktop through this one pipeline.

use crate::{EncodedFrame, MediaError, OpenH264Encoder, VideoEncoder};

pub struct VideoPipeline {
    encoder: OpenH264Encoder,
    /// `width * height * 4` bytes, zero-filled once at construction: the
    /// padding column/row beyond the real desktop stays black for the
    /// lifetime of the pipeline (no per-frame re-allocation).
    padded: Vec<u8>,
    /// Encoder geometry (both even), fixed at construction.
    width: usize,
    height: usize,
    /// The first frame after (re)construction is forced to be a keyframe so a
    /// fresh WebRTC receiver can resynchronize immediately. Later keyframes
    /// wait for PLI/FIR (Stage 1) or the encoder's own intra-period ceiling.
    need_keyframe: bool,
}

impl VideoPipeline {
    /// Builds a pipeline for a `width`x`height` desktop. I420 requires even
    /// dimensions; odd geometries are rounded up and the extra column and
    /// row are padded with black (zero) pixels. Browsers crop the padding in
    /// Stage 2.
    pub fn new(width: u32, height: u32) -> Result<Self, MediaError> {
        let width = width.next_multiple_of(2) as usize;
        let height = height.next_multiple_of(2) as usize;
        if width == 0 || height == 0 {
            return Err(MediaError::InvalidDimensions(0, 0));
        }
        Ok(Self {
            encoder: OpenH264Encoder::new(width as u32, height as u32)?,
            padded: vec![0; width * height * 4],
            width,
            height,
            need_keyframe: true,
        })
    }

    /// Encodes one full-desktop RGBA frame (`iw * ih * 4` bytes, row stride
    /// `iw * 4`) into an H.264 Annex-B access unit.
    pub fn encode_frame(
        &mut self,
        rgba: &[u8],
        iw: usize,
        ih: usize,
    ) -> Result<EncodedFrame, MediaError> {
        if rgba.len() != iw * ih * 4 || iw > self.width || ih > self.height {
            return Err(MediaError::BufferLengthMismatch {
                got: rgba.len(),
                expected: self.width * self.height * 4,
            });
        }
        let src_row = iw * 4;
        let dst_row = self.width * 4;
        for y in 0..ih {
            // Copy the real pixels row by row; the padding column and any
            // padding rows keep their zero (black) fill.
            self.padded[y * dst_row..y * dst_row + src_row]
                .copy_from_slice(&rgba[y * src_row..(y + 1) * src_row]);
        }
        let frame = self.encoder.encode(&self.padded, self.need_keyframe)?;
        self.need_keyframe = false;
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource as _;

    /// Deterministic frame: a bright block centred on a dark background, so
    /// geometry and padding assertions can tell real pixels from padding.
    fn video_frame(width: usize, height: usize) -> Vec<u8> {
        let mut rgba = vec![0u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let i = (y * width + x) * 4;
                let inside = x >= width / 4
                    && x < (3 * width) / 4
                    && y >= height / 4
                    && y < (3 * height) / 4;
                if inside {
                    rgba[i] = 0xd2;
                    rgba[i + 1] = 0x71;
                    rgba[i + 2] = 0x19;
                }
                rgba[i + 3] = 0xff;
            }
        }
        rgba
    }

    #[test]
    fn video_pipeline_rounds_odd_dimensions_up_and_pads_with_black() {
        // 321x241 is odd in both dimensions: I420 needs even geometry, so the
        // pipeline must encode at 322x242 and keep the extra column and row
        // black (zero) for the lifetime of the pipeline.
        let mut pipeline = VideoPipeline::new(321, 241).expect("pipeline builds");
        assert_eq!((pipeline.width, pipeline.height), (322, 242));

        let frame = video_frame(321, 241);
        let encoded = pipeline
            .encode_frame(&frame, 321, 241)
            .expect("encode succeeds");
        assert!(encoded.keyframe, "first frame must be a forced keyframe");
        assert!(!pipeline.need_keyframe, "keyframe flag must clear");

        let mut decoder = Decoder::new().expect("decoder builds");
        let image = decoder
            .decode(&encoded.data)
            .expect("decode succeeds")
            .expect("keyframe decodes immediately");
        assert_eq!(image.dimensions(), (322, 242));

        // Luma sanity, using thresholds that hold under both full-range
        // (black=0) and limited-range (black=16) conversions: the block
        // interior is bright, the background and the padding column
        // (x=321, one past the real desktop) and padding row (y=241) are
        // dark. The block ends well before the padding, so lossy encoding
        // cannot bleed into it.
        let (stride, _, _) = image.strides();
        let y = image.y();
        let luma = |x: usize, row: usize| y[row * stride + x] as i32;
        assert!(luma(160, 120) > 60, "block interior must be bright");
        assert!(
            luma(321, 120) < 40,
            "padding column must stay black, got {}",
            luma(321, 120)
        );
        assert!(
            luma(160, 241) < 40,
            "padding row must stay black, got {}",
            luma(160, 241)
        );
    }

    #[test]
    fn video_pipeline_rejects_degenerate_geometry() {
        assert!(VideoPipeline::new(0, 240).is_err());
        assert!(VideoPipeline::new(320, 0).is_err());

        let mut pipeline = VideoPipeline::new(64, 64).expect("pipeline builds");

        // A slice whose length disagrees with the declared geometry is a
        // caller bug, rejected without panicking.
        let mismatched = video_frame(8, 8); // len 8*8*4
        assert!(pipeline.encode_frame(&mismatched, 8, 9).is_err());

        // A desktop larger than the allocated geometry is rejected too.
        let oversized = vec![0u8; 65 * 64 * 4];
        assert!(pipeline.encode_frame(&oversized, 65, 64).is_err());

        // A frame smaller than the geometry is legitimate — it is padded
        // with black, exactly like an odd-dimensioned desktop.
        let tiny = video_frame(8, 8);
        assert!(pipeline.encode_frame(&tiny, 8, 8).is_ok());
    }
}
