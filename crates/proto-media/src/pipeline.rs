//! The H.264 delivery state shared by RDP and VNC: a fixed-geometry
//! encoder and a reusable RGBA scratch buffer for frames that need padding.

use crate::{rgba_len, EncodedFrame, MediaError, OpenH264Encoder, VideoEncoder};

pub struct VideoPipeline {
    encoder: Box<dyn VideoEncoder>,
    using_preferred: bool,
    padded: Vec<u8>,
    padded_source: (usize, usize),
    width: usize,
    height: usize,
    need_keyframe: bool,
}

impl VideoPipeline {
    /// Builds a software pipeline for a `width`x`height` desktop. I420
    /// requires even dimensions, so an extra row or column is padded black.
    pub fn new(width: u32, height: u32) -> Result<Self, MediaError> {
        Self::with_preferred_encoder(width, height, |_, _| None)
    }

    /// Tries a trusted optional encoder for the padded geometry at runtime.
    /// A factory returning `None` or an encoder with mismatched geometry
    /// selects built-in OpenH264. If the preferred encoder later errors or
    /// violates the access-unit checks, the same frame is retried in OpenH264
    /// as an IDR and the pipeline stays on software until rebuilt.
    ///
    /// The factory runs on the session path and must stay non-blocking:
    /// the hardware backend's factory only creates an isolated-worker
    /// proxy (no probe, no driver state, no wait), and
    /// [`Self::encode_frame`] awaits each frame under a bounded timeout.
    /// Encoders must not buffer, reorder, or combine frames. Output must
    /// match the WebRTC-negotiated H.264 profile and use parameter sets
    /// in-band at each IDR. [`Self::new`] needs no installed backend.
    pub fn with_preferred_encoder(
        width: u32,
        height: u32,
        preferred: impl FnOnce(u32, u32) -> Option<Box<dyn VideoEncoder>>,
    ) -> Result<Self, MediaError> {
        let invalid = || MediaError::InvalidDimensions(width, height);
        if width == 0 || height == 0 {
            return Err(invalid());
        }
        let width = width.checked_next_multiple_of(2).ok_or_else(invalid)?;
        let height = height.checked_next_multiple_of(2).ok_or_else(invalid)?;
        rgba_len(width as usize, height as usize).ok_or_else(invalid)?;
        let preferred = preferred(width, height).filter(|e| e.dimensions() == (width, height));
        let using_preferred = preferred.is_some();
        Ok(Self {
            encoder: match preferred {
                Some(encoder) => encoder,
                None => Box::new(OpenH264Encoder::new(width, height)?),
            },
            using_preferred,
            padded: Vec::new(),
            padded_source: (0, 0),
            width: width as usize,
            height: height as usize,
            need_keyframe: true,
        })
    }

    /// Requests an IDR with SPS and PPS on the next successfully encoded frame.
    pub fn request_keyframe(&mut self) {
        self.need_keyframe = true;
    }

    /// Encodes one full-desktop RGBA frame (`iw * ih * 4` bytes, row stride
    /// `iw * 4`) into an H.264 Annex-B access unit.
    ///
    /// Async: the hardware backend (Linux) dispatches each frame to its
    /// isolated worker and awaits the response under a bounded timeout, so
    /// a hung driver call can never block the session task; the software
    /// backend encodes synchronously inside the future.
    pub async fn encode_frame(
        &mut self,
        rgba: &[u8],
        iw: usize,
        ih: usize,
    ) -> Result<EncodedFrame, MediaError> {
        if iw == 0 || ih == 0 || iw > self.width || ih > self.height {
            return Err(MediaError::InvalidFrameDimensions(iw, ih));
        }
        let expected = iw * ih * 4; // bounded by the validated encoder geometry
        if rgba.len() != expected {
            return Err(MediaError::BufferLengthMismatch {
                got: rgba.len(),
                expected,
            });
        }
        let source = if (iw, ih) == (self.width, self.height) {
            rgba
        } else {
            if self.padded.is_empty() {
                self.padded.resize(self.width * self.height * 4, 0);
            } else if iw < self.padded_source.0 || ih < self.padded_source.1 {
                // A smaller source can expose pixels copied by an earlier frame.
                self.padded.fill(0);
            }
            self.padded_source = (iw, ih);
            let src_row = iw * 4;
            let dst_row = self.width * 4;
            for (src, dst) in rgba
                .chunks_exact(src_row)
                .zip(self.padded.chunks_exact_mut(dst_row))
            {
                dst[..src_row].copy_from_slice(src);
            }
            &self.padded
        };
        if self.using_preferred {
            match self.encoder.encode_async(source, self.need_keyframe).await {
                Ok(frame) if valid_access_unit(&frame, self.need_keyframe) => {
                    self.need_keyframe = false;
                    return Ok(frame);
                }
                _ => {
                    self.need_keyframe = true;
                    self.encoder =
                        Box::new(OpenH264Encoder::new(self.width as u32, self.height as u32)?);
                    self.using_preferred = false;
                }
            }
        }
        let frame = self
            .encoder
            .encode_async(source, self.need_keyframe)
            .await?;
        if self.need_keyframe && !valid_access_unit(&frame, true) {
            return Err(MediaError::Backend("expected an IDR with SPS and PPS"));
        }
        self.need_keyframe = false;
        Ok(frame)
    }
}

// Guard handoff and recovery without trying to decode or fully validate
// H.264. The backend must still produce exactly one complete access unit.
// Shared with the hardware-encoder probe (see `hw::vaapi`), which applies
// the same structural gate to its verification frame.
pub(crate) fn valid_access_unit(frame: &EncodedFrame, require_idr: bool) -> bool {
    if (require_idr && !frame.keyframe)
        || !(frame.data.starts_with(&[0, 0, 1]) || frame.data.starts_with(&[0, 0, 0, 1]))
    {
        return false;
    }
    let (mut sps, mut pps, mut picture) = (false, false, false);
    for nal in openh264::nal_units(&frame.data) {
        let Some((&header, payload)) = nal
            .strip_prefix(&[0, 0, 0, 1])
            .or_else(|| nal.strip_prefix(&[0, 0, 1]))
            .and_then(<[_]>::split_first)
        else {
            return false;
        };
        if header & 0x80 != 0 || payload.is_empty() {
            return false;
        }
        match header & 0x1f {
            7 => sps = true,
            8 => pps = true,
            1 if !frame.keyframe => picture = true,
            5 if frame.keyframe && sps && pps => picture = true,
            1 | 5 => return false,
            _ => {}
        }
    }
    picture
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource as _;
    use std::{future::Future, pin::Pin};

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

    #[tokio::test]
    async fn video_pipeline_rounds_odd_dimensions_up_and_pads_with_black() {
        // 321x241 is odd in both dimensions: I420 needs even geometry, so the
        // pipeline must encode at 322x242 and keep the extra column and row
        // black (zero) for the lifetime of the pipeline.
        let mut pipeline = VideoPipeline::new(321, 241).expect("pipeline builds");
        assert_eq!((pipeline.width, pipeline.height), (322, 242));

        let frame = video_frame(321, 241);
        let encoded = pipeline
            .encode_frame(&frame, 321, 241)
            .await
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

    #[tokio::test]
    async fn video_pipeline_borrows_full_size_rgba_and_reuses_clean_padding() {
        let rgba = vec![255; 64 * 64 * 4];
        let address = rgba.as_ptr() as usize;
        let mut pipeline = VideoPipeline::with_preferred_encoder(64, 64, |w, h| {
            Some(Box::new(TestEncoder {
                software: OpenH264Encoder::new(w, h).unwrap(),
                encode: move |software: &mut OpenH264Encoder, rgba: &[u8], force: bool| {
                    assert_eq!(rgba.as_ptr() as usize, address);
                    software.encode(rgba, force)
                },
            }))
        })
        .unwrap();
        assert!(pipeline.encode_frame(&rgba, 64, 64).await.unwrap().keyframe);
        assert!(pipeline.using_preferred);
        assert_eq!(pipeline.padded.capacity(), 0);

        let mut pipeline = VideoPipeline::new(64, 64).unwrap();
        let _ = pipeline
            .encode_frame(&rgba[..63 * 63 * 4], 63, 63)
            .await
            .unwrap();
        let address = pipeline.padded.as_ptr();
        let _ = pipeline
            .encode_frame(&rgba[..32 * 32 * 4], 32, 32)
            .await
            .unwrap();
        assert_eq!(pipeline.padded.as_ptr(), address);
        assert!(pipeline.padded[32 * 4..64 * 4].iter().all(|&b| b == 0));
        assert!(pipeline.padded[32 * 64 * 4..].iter().all(|&b| b == 0));
    }

    struct TestEncoder<F> {
        software: OpenH264Encoder,
        encode: F,
    }

    impl<F> VideoEncoder for TestEncoder<F>
    where
        F: FnMut(&mut OpenH264Encoder, &[u8], bool) -> Result<EncodedFrame, MediaError> + Send,
    {
        fn encode_async<'a>(
            &'a mut self,
            rgba: &'a [u8],
            force: bool,
        ) -> Pin<Box<dyn Future<Output = Result<EncodedFrame, MediaError>> + Send + 'a>> {
            Box::pin(async move { (self.encode)(&mut self.software, rgba, force) })
        }

        fn dimensions(&self) -> (u32, u32) {
            self.software.dimensions()
        }
    }

    #[tokio::test]
    async fn pipeline_falls_back_when_preferred_backend_is_unavailable_or_wrong_size() {
        let frame = video_frame(63, 63);
        for candidate in [None, Some(OpenH264Encoder::new(64, 66).unwrap())] {
            let mut pipeline = VideoPipeline::with_preferred_encoder(63, 63, |w, h| {
                assert_eq!((w, h), (64, 64));
                candidate.map(|encoder| Box::new(encoder) as Box<dyn VideoEncoder>)
            })
            .unwrap();
            assert!(!pipeline.using_preferred);
            assert!(
                pipeline
                    .encode_frame(&frame, 63, 63)
                    .await
                    .unwrap()
                    .keyframe
            );
        }
    }

    #[tokio::test]
    async fn pipeline_retries_backend_failure_as_independently_decodable_idr() {
        let mut calls = 0;
        let mut pipeline = VideoPipeline::with_preferred_encoder(64, 64, |w, h| {
            Some(Box::new(TestEncoder {
                software: OpenH264Encoder::new(w, h).unwrap(),
                encode: move |software: &mut OpenH264Encoder, rgba: &[u8], force: bool| {
                    calls += 1;
                    match calls {
                        1 => {
                            assert!(force);
                            software.encode(rgba, force)
                        }
                        2 => {
                            assert!(!force);
                            Err(MediaError::Backend("simulated device failure"))
                        }
                        _ => panic!("failed backend must not be called again"),
                    }
                },
            }))
        })
        .unwrap();
        let src = video_frame(64, 64);
        assert!(pipeline.encode_frame(&src, 64, 64).await.unwrap().keyframe);
        assert!(pipeline.using_preferred);
        let white = vec![255; src.len()];
        let recovery = pipeline.encode_frame(&white, 64, 64).await.unwrap();
        assert!(!pipeline.using_preferred);
        assert!(recovery.keyframe);
        let mut decoder = Decoder::new().unwrap();
        let image = decoder.decode(&recovery.data).unwrap().unwrap();
        assert_eq!(image.dimensions(), (64, 64));
        assert!(image.y()[0] > 200, "fallback must encode the failing input");
        assert!(pipeline.encode_frame(&src, 64, 64).await.is_ok());
    }

    #[tokio::test]
    async fn pipeline_falls_back_if_preferred_backend_ignores_keyframe_request() {
        let mut calls = 0;
        let mut pipeline = VideoPipeline::with_preferred_encoder(64, 64, |w, h| {
            Some(Box::new(TestEncoder {
                software: OpenH264Encoder::new(w, h).unwrap(),
                encode: move |software: &mut OpenH264Encoder, rgba: &[u8], force: bool| {
                    assert!(force);
                    calls += 1;
                    if calls == 1 {
                        return software.encode(rgba, force);
                    }
                    Ok(EncodedFrame {
                        data: vec![0, 0, 0, 1, 0x65, 0x80], // IDR NAL without SPS/PPS
                        keyframe: true,
                    })
                },
            }))
        })
        .unwrap();
        let src = video_frame(64, 64);
        assert!(pipeline.encode_frame(&src, 64, 64).await.unwrap().keyframe);
        assert!(pipeline.using_preferred);
        pipeline.request_keyframe();
        let recovery = pipeline.encode_frame(&src, 64, 64).await.unwrap();
        assert!(!pipeline.using_preferred);
        assert!(valid_access_unit(&recovery, true));
    }

    #[tokio::test]
    async fn video_pipeline_rejects_degenerate_geometry() {
        assert!(VideoPipeline::new(0, 240).is_err());
        assert!(VideoPipeline::new(320, 0).is_err());
        assert!(VideoPipeline::new(u32::MAX, 64).is_err());
        assert!(VideoPipeline::new(u32::MAX - 1, u32::MAX - 1).is_err());

        let mut pipeline = VideoPipeline::new(64, 64).expect("pipeline builds");

        // A slice whose length disagrees with the declared geometry is a
        // caller bug, rejected without panicking.
        let mismatched = video_frame(8, 8); // len 8*8*4
        assert!(pipeline.encode_frame(&mismatched, 8, 9).await.is_err());

        // A desktop larger than the allocated geometry is rejected too.
        let oversized = vec![0u8; 65 * 64 * 4];
        assert!(pipeline.encode_frame(&oversized, 65, 64).await.is_err());
        assert!(pipeline.encode_frame(&[], usize::MAX, 64).await.is_err());

        // A frame smaller than the geometry is legitimate — it is padded
        // with black, exactly like an odd-dimensioned desktop.
        let tiny = video_frame(8, 8);
        assert!(pipeline.encode_frame(&tiny, 8, 8).await.is_ok());
    }
}
