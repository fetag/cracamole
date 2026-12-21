//! Runtime FFI bindings for libva (VA-API), loaded with `libloading`.
//!
//! The struct layouts, enum values, and function signatures in this module
//! mirror the canonical libva headers (`va/va.h`, `va/va_enc_h264.h`,
//! `va/drm/va_drm.h`, `va/va_vpp.h` from intel/libva) exactly: same field
//! order, same types, `#[repr(C)]` so the Rust compiler reproduces the C
//! ABI layout including padding. C unions whose members are bitfields are
//! mirrored as the union's `uint32_t value` member with the bit positions
//! derived from the C bitfield declaration order (LSB-first allocation, as
//! produced by GCC/Clang on every architecture libva supports); each
//! position is documented at the constant below.
//!
//! Nothing here links against libva at build time: [`VaapiLibrary::load`]
//! dlopen's the library at runtime and resolves every symbol the encoder
//! needs, so a host without libva (or with an incompatible one) simply
//! fails the load and the caller falls back to the software encoder.
//!
//! Safety contract: every `unsafe` FFI call site lives in this module or in
//! [`crate::hw::vaapi`], which checks every `VAStatus`, bounds every buffer
//! length, and validates driver-provided geometry (pitches/offsets) before
//! use. Driver-reported values are never trusted without those checks.

use std::ffi::{c_void, CStr};
use std::sync::Arc;

/// `VADisplay` (va.h): an opaque window-system-dependent display handle.
pub type VADisplay = *mut c_void;
/// C `enum VAStatus` (va.h) — `int`-sized.
pub type VAStatus = i32;
/// `VAGenericID` (va.h) = `unsigned int`; the basis of every VA id type.
pub type VAGenericID = u32;
pub type VAConfigID = VAGenericID;
pub type VAContextID = VAGenericID;
pub type VASurfaceID = VAGenericID;
pub type VABufferID = VAGenericID;
pub type VAImageID = VAGenericID;

/// `VA_INVALID_ID` (va.h).
pub const VA_INVALID_ID: VAGenericID = 0xffffffff;
/// `VA_STATUS_SUCCESS` (va.h).
pub const VA_STATUS_SUCCESS: VAStatus = 0;
/// `VA_PADDING_LOW` (va.h): the trailing reserved padding of VA structs.
pub const VA_PADDING_LOW: usize = 4;

// ---------------------------------------------------------------------------
// Profiles, entrypoints, attributes, rate-control and runtime-format values.
// ---------------------------------------------------------------------------

/// C `enum VAProfile` (va.h). Only the H.264 profiles relevant here are
/// named; the WebRTC layer negotiates constrained-baseline
/// (`profile-level-id=42e01f`), so higher profiles are never selected.
pub type VAProfile = i32;
/// `VAProfileH264Baseline` (va.h; marked `va_deprecated_enum` upstream but
/// still reported and accepted by drivers).
pub const VA_PROFILE_H264_BASELINE: VAProfile = 5;
/// `VAProfileH264Main` (va.h) — NOT encodable by this backend (profile
/// incompatibility with the negotiated WebRTC profile).
#[allow(dead_code)]
pub const VA_PROFILE_H264_MAIN: VAProfile = 6;
/// `VAProfileH264High` (va.h) — NOT encodable by this backend.
#[allow(dead_code)]
pub const VA_PROFILE_H264_HIGH: VAProfile = 7;
/// `VAProfileH264ConstrainedBaseline` (va.h) — matches the negotiated
/// `42e01f` WebRTC profile; preferred.
pub const VA_PROFILE_H264_CONSTRAINED_BASELINE: VAProfile = 13;

/// C `enum VAEntrypoint` (va.h).
pub type VAEntrypoint = i32;
/// `VAEntrypointEncSlice` (va.h): slice-level encode.
pub const VA_ENTRYPOINT_ENC_SLICE: VAEntrypoint = 6;
/// `VAEntrypointEncSliceLP` (va.h): low-power slice-level encode.
pub const VA_ENTRYPOINT_ENC_SLICE_LP: VAEntrypoint = 8;

/// C `enum VAConfigAttribType` (va.h).
pub type VAConfigAttribType = i32;
/// `VAConfigAttribRTFormat` (va.h).
pub const VA_CONFIG_ATTRIB_RT_FORMAT: VAConfigAttribType = 0;
/// `VAConfigAttribRateControl` (va.h).
pub const VA_CONFIG_ATTRIB_RATE_CONTROL: VAConfigAttribType = 5;
/// `VAConfigAttribEncMaxRefFrames` (va.h).
#[allow(dead_code)]
pub const VA_CONFIG_ATTRIB_ENC_MAX_REF_FRAMES: VAConfigAttribType = 13;

/// `VAConfigAttrib` (va.h). The C field is named `type`; renamed here
/// because `type` is a Rust keyword (field layout is unaffected).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VAConfigAttrib {
    /// C `VAConfigAttribType type`.
    pub kind: VAConfigAttribType,
    /// OR'd flags / value for this attribute.
    pub value: u32,
}

/// Rate-control mode bits for `VAConfigAttribRateControl` (va.h).
/// `VA_RC_NONE` is part of the faithful constant mirror but unused by the
/// selection preference order.
#[allow(dead_code)]
pub const VA_RC_NONE: u32 = 0x00000001;
/// `VA_RC_CBR` (va.h).
pub const VA_RC_CBR: u32 = 0x00000002;
/// `VA_RC_VBR` (va.h).
pub const VA_RC_VBR: u32 = 0x00000004;
/// `VA_RC_CQP` (va.h): constant QP, no bitrate target.
pub const VA_RC_CQP: u32 = 0x00000010;
/// `VA_RC_VBR_CONSTRAINED` (va.h).
pub const VA_RC_VBR_CONSTRAINED: u32 = 0x00000020;

/// `VA_RT_FORMAT_YUV420` (va.h): planar 8-bit 4:2:0 (I420) — the surface
/// format this backend requests for encoder input and reconstruction.
pub const VA_RT_FORMAT_YUV420: u32 = 0x00000001;

/// `VA_PROGRESSIVE` (va.h): progressive-only context flag.
pub const VA_PROGRESSIVE: i32 = 0x1;

/// C `enum VABufferType` (va.h) — encode buffer types used here.
pub type VABufferType = i32;
/// `VAEncCodedBufferType` (va.h): the encoded-bitstream output buffer.
pub const VA_ENC_CODED_BUFFER_TYPE: VABufferType = 21;
/// `VAEncSequenceParameterBufferType` (va.h).
pub const VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE: VABufferType = 22;
/// `VAEncPictureParameterBufferType` (va.h).
pub const VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE: VABufferType = 23;
/// `VAEncSliceParameterBufferType` (va.h).
pub const VA_ENC_SLICE_PARAMETER_BUFFER_TYPE: VABufferType = 24;
/// `VAEncMiscParameterBufferType` (va.h).
pub const VA_ENC_MISC_PARAMETER_BUFFER_TYPE: VABufferType = 27;

/// C `enum VAEncMiscParameterType` (va.h).
pub type VAEncMiscParameterType = i32;
/// `VAEncMiscParameterTypeRateControl` (va.h).
pub const VA_ENC_MISC_PARAMETER_TYPE_RATE_CONTROL: VAEncMiscParameterType = 1;

/// `VA_PICTURE_H264_INVALID` (va.h).
pub const VA_PICTURE_H264_INVALID: u32 = 0x00000001;
/// `VA_PICTURE_H264_SHORT_TERM_REFERENCE` (va.h).
pub const VA_PICTURE_H264_SHORT_TERM_REFERENCE: u32 = 0x00000008;

/// Coded-buffer segment status flags (va.h `VA_CODED_BUF_STATUS_*`).
/// Only the two failure-indicating masks are checked per segment; the
/// remaining flags (average QP, large-slice, bitrate notices) are advisory
/// and deliberately ignored.
/// `VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW` (va.h).
pub const VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW: u32 = 0x1000;
/// `VA_CODED_BUF_STATUS_BAD_BITSTREAM` (va.h).
pub const VA_CODED_BUF_STATUS_BAD_BITSTREAM: u32 = 0x8000;

// ---------------------------------------------------------------------------
// Bitfield layouts (C unions mirrored as their `uint32_t value` member).
//
// Bit positions follow the C bitfield declaration order, allocated LSB-first
// as GCC/Clang do on every architecture libva supports. Verified against
// va_enc_h264.h (seq/pic fields) and va.h (rc_flags).
// ---------------------------------------------------------------------------

/// `VAEncSequenceParameterBufferH264::seq_fields` bit layout:
/// chroma_format_idc:2 (0-1), frame_mbs_only_flag:1 (2),
/// mb_adaptive_frame_field_flag:1 (3), seq_scaling_matrix_present_flag:1 (4),
/// direct_8x8_inference_flag:1 (5), log2_max_frame_num_minus4:4 (6-9),
/// pic_order_cnt_type:2 (10-11), log2_max_pic_order_cnt_lsb_minus4:4 (12-15),
/// delta_pic_order_always_zero_flag:1 (16).
#[allow(clippy::too_many_arguments)]
pub const fn seq_fields_value(
    chroma_format_idc: u32,
    frame_mbs_only_flag: u32,
    mb_adaptive_frame_field_flag: u32,
    seq_scaling_matrix_present_flag: u32,
    direct_8x8_inference_flag: u32,
    log2_max_frame_num_minus4: u32,
    pic_order_cnt_type: u32,
    log2_max_pic_order_cnt_lsb_minus4: u32,
    delta_pic_order_always_zero_flag: u32,
) -> u32 {
    chroma_format_idc // bits 0-1
        | (frame_mbs_only_flag << 2)
        | (mb_adaptive_frame_field_flag << 3)
        | (seq_scaling_matrix_present_flag << 4)
        | (direct_8x8_inference_flag << 5)
        | (log2_max_frame_num_minus4 << 6)
        | (pic_order_cnt_type << 10)
        | (log2_max_pic_order_cnt_lsb_minus4 << 12)
        | (delta_pic_order_always_zero_flag << 16)
}

/// `VAEncPictureParameterBufferH264::pic_fields` bit layout:
/// idr_pic_flag:1 (0), reference_pic_flag:2 (1-2),
/// entropy_coding_mode_flag:1 (3), weighted_pred_flag:1 (4),
/// weighted_bipred_idc:2 (5-6), constrained_intra_pred_flag:1 (7),
/// transform_8x8_mode_flag:1 (8), deblocking_filter_control_present_flag:1 (9),
/// redundant_pic_cnt_present_flag:1 (10), pic_order_present_flag:1 (11),
/// pic_scaling_matrix_present_flag:1 (12).
#[allow(clippy::too_many_arguments)]
pub const fn pic_fields_value(
    idr_pic_flag: u32,
    reference_pic_flag: u32,
    entropy_coding_mode_flag: u32,
    weighted_pred_flag: u32,
    weighted_bipred_idc: u32,
    constrained_intra_pred_flag: u32,
    transform_8x8_mode_flag: u32,
    deblocking_filter_control_present_flag: u32,
    redundant_pic_cnt_present_flag: u32,
    pic_order_present_flag: u32,
    pic_scaling_matrix_present_flag: u32,
) -> u32 {
    idr_pic_flag // bit 0
        | (reference_pic_flag << 1)
        | (entropy_coding_mode_flag << 3)
        | (weighted_pred_flag << 4)
        | (weighted_bipred_idc << 5)
        | (constrained_intra_pred_flag << 7)
        | (transform_8x8_mode_flag << 8)
        | (deblocking_filter_control_present_flag << 9)
        | (redundant_pic_cnt_present_flag << 10)
        | (pic_order_present_flag << 11)
        | (pic_scaling_matrix_present_flag << 12)
}

// ---------------------------------------------------------------------------
// H.264 encode parameter structures (va/va_enc_h264.h).
// ---------------------------------------------------------------------------

/// `VAPictureH264` (va.h): one DPB / reference picture entry.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VAPictureH264 {
    /// Reconstructed-picture surface (or `VA_INVALID_ID`).
    pub picture_id: VASurfaceID,
    /// `frame_num` of the picture.
    pub frame_idx: u32,
    /// OR of `VA_PICTURE_H264_*` flags.
    pub flags: u32,
    /// C `TopFieldOrderCnt`.
    pub top_field_order_cnt: i32,
    /// C `BottomFieldOrderCnt`.
    pub bottom_field_order_cnt: i32,
    /// `va_reserved[VA_PADDING_LOW]`, must be zero.
    pub va_reserved: [u32; VA_PADDING_LOW],
}

impl VAPictureH264 {
    /// An "invalid picture" entry (spec section 8.2.5.2 style filler).
    pub const fn invalid() -> Self {
        Self {
            picture_id: VA_INVALID_ID,
            frame_idx: 0,
            flags: VA_PICTURE_H264_INVALID,
            top_field_order_cnt: 0,
            bottom_field_order_cnt: 0,
            va_reserved: [0; VA_PADDING_LOW],
        }
    }

    /// A short-term reference entry describing one previously encoded
    /// picture on `surface`.
    pub const fn short_term_ref(surface: VASurfaceID, frame_idx: u32, poc: i32) -> Self {
        Self {
            picture_id: surface,
            frame_idx,
            flags: VA_PICTURE_H264_SHORT_TERM_REFERENCE,
            top_field_order_cnt: poc,
            bottom_field_order_cnt: poc,
            va_reserved: [0; VA_PADDING_LOW],
        }
    }
}

/// `VAEncSequenceParameterBufferH264` (va_enc_h264.h): the SPS inputs.
/// The driver assembles the SPS NAL from these fields plus the picture
/// and slice parameter buffers.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VAEncSequenceParameterBufferH264 {
    /// C `seq_parameter_set_id`.
    pub seq_parameter_set_id: u8,
    /// C `level_idc` (H.264 level code, e.g. 51 = level 5.1).
    pub level_idc: u8,
    /// C `intra_period`: period between I frames.
    pub intra_period: u32,
    /// C `intra_idr_period`: period between IDR frames.
    pub intra_idr_period: u32,
    /// C `ip_period`: period between I/P frames.
    pub ip_period: u32,
    /// C `bits_per_second`: initial CBR/VBR target.
    pub bits_per_second: u32,
    /// C `max_num_ref_frames`.
    pub max_num_ref_frames: u32,
    /// C `picture_width_in_mbs` (macroblocks, not minus one).
    pub picture_width_in_mbs: u16,
    /// C `picture_height_in_mbs` (macroblocks / frame MBs).
    pub picture_height_in_mbs: u16,
    /// C `seq_fields` union — see [`seq_fields_value`].
    pub seq_fields: u32,
    /// C `bit_depth_luma_minus8`.
    pub bit_depth_luma_minus8: u8,
    /// C `bit_depth_chroma_minus8`.
    pub bit_depth_chroma_minus8: u8,
    /// C `num_ref_frames_in_pic_order_cnt_cycle` (pic_order_cnt_type 1 only).
    pub num_ref_frames_in_pic_order_cnt_cycle: u8,
    /// C `offset_for_non_ref_pic` (pic_order_cnt_type 1 only).
    pub offset_for_non_ref_pic: i32,
    /// C `offset_for_top_to_bottom_field` (pic_order_cnt_type 1 only).
    pub offset_for_top_to_bottom_field: i32,
    /// C `offset_for_ref_frame[256]` (pic_order_cnt_type 1 only).
    pub offset_for_ref_frame: [i32; 256],
    /// C `frame_cropping_flag`.
    pub frame_cropping_flag: u8,
    /// C `frame_crop_left_offset` (chroma units).
    pub frame_crop_left_offset: u32,
    /// C `frame_crop_right_offset` (chroma units).
    pub frame_crop_right_offset: u32,
    /// C `frame_crop_top_offset` (chroma units).
    pub frame_crop_top_offset: u32,
    /// C `frame_crop_bottom_offset` (chroma units).
    pub frame_crop_bottom_offset: u32,
    /// C `vui_parameters_present_flag`.
    pub vui_parameters_present_flag: u8,
    /// C `vui_fields` union — always zero here (no VUI).
    pub vui_fields: u32,
    /// C `aspect_ratio_idc`.
    pub aspect_ratio_idc: u8,
    /// C `sar_width`.
    pub sar_width: u32,
    /// C `sar_height`.
    pub sar_height: u32,
    /// C `num_units_in_tick`.
    pub num_units_in_tick: u32,
    /// C `time_scale`.
    pub time_scale: u32,
    /// `va_reserved[VA_PADDING_LOW]`, must be zero.
    pub va_reserved: [u32; VA_PADDING_LOW],
}

/// `VAEncPictureParameterBufferH264` (va_enc_h264.h): the per-picture
/// parameters. The C `pic_fields` bit union is mirrored as its `uint32_t`
/// member (see [`pic_fields_value`]); the C PPS syntax elements that live
/// in this union (entropy coding, 8x8 transforms, deblocking control
/// presence, …) are what the driver writes into the generated PPS.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VAEncPictureParameterBufferH264 {
    /// C `CurrPic`: the reconstruction ("scratch") surface for this picture.
    pub curr_pic: VAPictureH264,
    /// C `ReferenceFrames[16]`: the DPB; unused slots are `invalid()`.
    pub reference_frames: [VAPictureH264; 16],
    /// C `coded_buf`: a `VAEncCodedBufferType` buffer for the output AU.
    pub coded_buf: VABufferID,
    /// C `pic_parameter_set_id`.
    pub pic_parameter_set_id: u8,
    /// C `seq_parameter_set_id`.
    pub seq_parameter_set_id: u8,
    /// C `last_picture`: EOSEQ/EOSTREAM flags, 0 here.
    pub last_picture: u8,
    /// C `frame_num`.
    pub frame_num: u16,
    /// C `pic_init_qp` (`pic_init_qp_minus26 + 26`).
    pub pic_init_qp: u8,
    /// C `num_ref_idx_l0_active_minus1`.
    pub num_ref_idx_l0_active_minus1: u8,
    /// C `num_ref_idx_l1_active_minus1`.
    pub num_ref_idx_l1_active_minus1: u8,
    /// C `chroma_qp_index_offset`.
    pub chroma_qp_index_offset: i8,
    /// C `second_chroma_qp_index_offset`.
    pub second_chroma_qp_index_offset: i8,
    /// C `pic_fields` union — see [`pic_fields_value`].
    pub pic_fields: u32,
    /// `va_reserved[VA_PADDING_LOW]`, must be zero.
    pub va_reserved: [u32; VA_PADDING_LOW],
}

/// `VAEncSliceParameterBufferH264` (va_enc_h264.h): a single slice covering
/// the whole frame. Weighted-prediction fields are zeroed (weighted
/// prediction is off); `RefPicList0`/`RefPicList1` entries beyond the active
/// references are `invalid()`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VAEncSliceParameterBufferH264 {
    /// C `macroblock_address`: 0 for a full-frame single slice.
    pub macroblock_address: u32,
    /// C `num_macroblocks`: mb_width * mb_height.
    pub num_macroblocks: u32,
    /// C `macroblock_info`: `VA_INVALID_ID` (per-MB control unused).
    pub macroblock_info: VABufferID,
    /// C `slice_type`: 2 = I (IDR), 0 = P (no switching slices).
    pub slice_type: u8,
    /// C `pic_parameter_set_id`.
    pub pic_parameter_set_id: u8,
    /// C `idr_pic_id`.
    pub idr_pic_id: u16,
    /// C `pic_order_cnt_lsb` (pic_order_cnt_type 0).
    pub pic_order_cnt_lsb: u16,
    /// C `delta_pic_order_cnt_bottom`.
    pub delta_pic_order_cnt_bottom: i32,
    /// C `delta_pic_order_cnt[2]` (pic_order_cnt_type 1).
    pub delta_pic_order_cnt: [i32; 2],
    /// C `direct_spatial_mv_pred_flag` (B slices only).
    pub direct_spatial_mv_pred_flag: u8,
    /// C `num_ref_idx_active_override_flag`.
    pub num_ref_idx_active_override_flag: u8,
    /// C `num_ref_idx_l0_active_minus1`.
    pub num_ref_idx_l0_active_minus1: u8,
    /// C `num_ref_idx_l1_active_minus1`.
    pub num_ref_idx_l1_active_minus1: u8,
    /// C `RefPicList0[32]`.
    pub ref_pic_list0: [VAPictureH264; 32],
    /// C `RefPicList1[32]`.
    pub ref_pic_list1: [VAPictureH264; 32],
    /// C `luma_log2_weight_denom`.
    pub luma_log2_weight_denom: u8,
    /// C `chroma_log2_weight_denom`.
    pub chroma_log2_weight_denom: u8,
    /// C `luma_weight_l0_flag`.
    pub luma_weight_l0_flag: u8,
    /// C `luma_weight_l0[32]`.
    pub luma_weight_l0: [i16; 32],
    /// C `luma_offset_l0[32]`.
    pub luma_offset_l0: [i16; 32],
    /// C `chroma_weight_l0_flag`.
    pub chroma_weight_l0_flag: u8,
    /// C `chroma_weight_l0[32][2]`.
    pub chroma_weight_l0: [[i16; 2]; 32],
    /// C `chroma_offset_l0[32][2]`.
    pub chroma_offset_l0: [[i16; 2]; 32],
    /// C `luma_weight_l1_flag`.
    pub luma_weight_l1_flag: u8,
    /// C `luma_weight_l1[32]`.
    pub luma_weight_l1: [i16; 32],
    /// C `luma_offset_l1[32]`.
    pub luma_offset_l1: [i16; 32],
    /// C `chroma_weight_l1_flag`.
    pub chroma_weight_l1_flag: u8,
    /// C `chroma_weight_l1[32][2]`.
    pub chroma_weight_l1: [[i16; 2]; 32],
    /// C `chroma_offset_l1[32][2]`.
    pub chroma_offset_l1: [[i16; 2]; 32],
    /// C `cabac_init_idc` (0: CAVLC).
    pub cabac_init_idc: u8,
    /// C `slice_qp_delta`.
    pub slice_qp_delta: i8,
    /// C `disable_deblocking_filter_idc` (0: use picture-level deblocking).
    pub disable_deblocking_filter_idc: u8,
    /// C `slice_alpha_c0_offset_div2`.
    pub slice_alpha_c0_offset_div2: i8,
    /// C `slice_beta_offset_div2`.
    pub slice_beta_offset_div2: i8,
    /// `va_reserved[VA_PADDING_LOW]`, must be zero.
    pub va_reserved: [u32; VA_PADDING_LOW],
}

/// `VAEncMiscParameterRateControl` (va.h): the rate-control misc parameter
/// payload. The C `rc_flags` bit union is mirrored as its `uint32_t` member
/// (all-zero here: no RC reset, default frame-skip/bit-stuffing/MB-RC,
/// temporal id 0, normal frame tolerance).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VAEncMiscParameterRateControl {
    /// C `bits_per_second`: maximum (and, at target_percentage=100, target)
    /// bitrate.
    pub bits_per_second: u32,
    /// C `target_percentage` (ignored by CBR).
    pub target_percentage: u32,
    /// C `window_size` in milliseconds.
    pub window_size: u32,
    /// C `initial_qp` (0: driver default).
    pub initial_qp: u32,
    /// C `min_qp` (0: driver default).
    pub min_qp: u32,
    /// C `basic_unit_size` (0: unused).
    pub basic_unit_size: u32,
    /// C `rc_flags` union.
    pub rc_flags: u32,
    /// C `ICQ_quality_factor` (deprecated ICQ field, 0 here).
    pub icq_quality_factor: u32,
    /// C `max_qp` (0: driver default).
    pub max_qp: u32,
    /// C `quality_factor` (0: unused).
    pub quality_factor: u32,
    /// C `target_frame_size` (0: no limit).
    pub target_frame_size: u32,
    /// `va_reserved[VA_PADDING_LOW]`, must be zero.
    pub va_reserved: [u32; VA_PADDING_LOW],
}

/// Builds the `VAEncMiscParameterBuffer` payload for a misc parameter:
/// the C struct is `{ VAEncMiscParameterType type; uint32_t data[]; }`,
/// i.e. the 4-byte type followed by the payload bytes (va.h).
pub fn misc_parameter_buffer(typ: VAEncMiscParameterType, payload: &[u8]) -> Vec<u8> {
    let mut buffer = Vec::with_capacity(4 + payload.len());
    buffer.extend_from_slice(&typ.to_ne_bytes());
    buffer.extend_from_slice(payload);
    buffer
}

// ---------------------------------------------------------------------------
// Images and coded-buffer segments.
// ---------------------------------------------------------------------------

/// `VAImageFormat` (va.h).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VAImageFormat {
    /// C `fourcc`.
    pub fourcc: u32,
    /// C `byte_order`.
    pub byte_order: u32,
    /// C `bits_per_pixel`.
    pub bits_per_pixel: u32,
    /// C `depth` (RGB formats).
    pub depth: u32,
    /// C `red_mask`.
    pub red_mask: u32,
    /// C `green_mask`.
    pub green_mask: u32,
    /// C `blue_mask`.
    pub blue_mask: u32,
    /// C `alpha_mask`.
    pub alpha_mask: u32,
    /// `va_reserved[VA_PADDING_LOW]`.
    pub va_reserved: [u32; VA_PADDING_LOW],
}

/// `VAImage` (va.h): a CPU-accessible view of a surface. `buf` is a
/// `VAImageBufferType` buffer mapped with vaMapBuffer/vaUnmapBuffer; the
/// per-plane `pitches`/`offsets` describe the driver's layout, which is
/// never assumed to equal the packed minimum.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VAImage {
    /// C `image_id`.
    pub image_id: VAImageID,
    /// C `format`.
    pub format: VAImageFormat,
    /// C `buf`: the image-data buffer (map/unmap for CPU access).
    pub buf: VABufferID,
    /// C `width`.
    pub width: u16,
    /// C `height`.
    pub height: u16,
    /// C `data_size`: total bytes behind `buf`.
    pub data_size: u32,
    /// C `num_planes` (at most 3).
    pub num_planes: u32,
    /// C `pitches[3]`: scanline stride per plane.
    pub pitches: [u32; 3],
    /// C `offsets[3]`: byte offset of each plane start.
    pub offsets: [u32; 3],
    /// C `num_palette_entries` (0 for non-palettized).
    pub num_palette_entries: i32,
    /// C `entry_bytes` (palettized formats only).
    pub entry_bytes: i32,
    /// C `component_order[4]` (palettized formats only).
    pub component_order: [i8; 4],
    /// `va_reserved[VA_PADDING_LOW]`.
    pub va_reserved: [u32; VA_PADDING_LOW],
}

/// `VACodedBufferSegment` (va.h): one element of the linked list that
/// vaMapBuffer exposes for a `VAEncCodedBufferType` buffer, terminated by
/// `next == NULL`. Each segment carries `size` bytes at `buf` plus driver
/// status flags.
#[repr(C)]
pub struct VACodedBufferSegment {
    /// Segment data size in bytes.
    pub size: u32,
    /// Bit offset into the data where the video data starts.
    pub bit_offset: u32,
    /// Driver status (`VA_CODED_BUF_STATUS_*`).
    pub status: u32,
    /// C `reserved`.
    pub reserved: u32,
    /// Pointer to the segment data.
    pub buf: *mut c_void,
    /// Pointer to the next segment, or null.
    pub next: *mut c_void,
    /// `va_reserved[VA_PADDING_LOW]`.
    pub va_reserved: [u32; VA_PADDING_LOW],
}

impl VACodedBufferSegment {
    /// The segment's failure flags, if any.
    pub const fn failure_status(&self) -> bool {
        self.status & (VA_CODED_BUF_STATUS_BAD_BITSTREAM | VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW)
            != 0
    }
}

// ---------------------------------------------------------------------------
// Dynamically loaded library.
// ---------------------------------------------------------------------------

/// Every core libva entry point this backend uses, as raw function
/// pointers. The pointers stay valid while the owning [`VaapiLibrary`]
/// (and its dlopen reference) lives; callers must not use them after the
/// library is dropped.
///
/// `vaGetDisplayDRM` is deliberately NOT part of this struct: on standard
/// Linux it is exported by the DRM backend library (`libva-drm.so.2`),
/// not by the core `libva.so.2` (confirmed against the libva tree: the
/// symbol lives in `va/drm/va_drm.c`, built into the DRM backend). It is
/// loaded separately by [`DrmLibrary`]; both handles are kept for the
/// caller's lifetime.
#[allow(non_camel_case_types)]
#[derive(Clone)]
pub struct VaapiLibrary {
    /// Keeps the dlopen reference alive for the struct's lifetime (and
    /// for every clone's: the `Arc` shares one load, so the resolved
    /// function pointers stay valid as long as any clone lives).
    _handle: Arc<libloading::Library>,
    /// `VAStatus vaInitialize(VADisplay, int*, int*)`.
    pub va_initialize: unsafe extern "C" fn(VADisplay, *mut i32, *mut i32) -> VAStatus,
    /// `VAStatus vaTerminate(VADisplay)`.
    pub va_terminate: unsafe extern "C" fn(VADisplay) -> VAStatus,
    /// `int vaMaxNumProfiles(VADisplay)` (va.h): the driver-declared
    /// upper bound of its profile list. `vaQueryConfigProfiles` requires
    /// a buffer of at least this many entries — the allocation contract
    /// for the query (a post-write count check is not a substitute).
    pub va_max_num_profiles: unsafe extern "C" fn(VADisplay) -> i32,
    /// `int vaMaxNumEntrypoints(VADisplay)` (va.h): same allocation
    /// contract for a profile's entrypoint list.
    pub va_max_num_entrypoints: unsafe extern "C" fn(VADisplay) -> i32,
    /// `VAStatus vaQueryConfigProfiles(VADisplay, VAProfile*, int*)`.
    pub va_query_config_profiles:
        unsafe extern "C" fn(VADisplay, *mut VAProfile, *mut i32) -> VAStatus,
    /// `VAStatus vaQueryConfigEntrypoints(VADisplay, VAProfile, VAEntrypoint*, int*)`.
    pub va_query_config_entrypoints:
        unsafe extern "C" fn(VADisplay, VAProfile, *mut VAEntrypoint, *mut i32) -> VAStatus,
    /// `VAStatus vaGetConfigAttributes(VADisplay, VAProfile, VAEntrypoint, VAConfigAttrib*, int)`.
    pub va_get_config_attributes: unsafe extern "C" fn(
        VADisplay,
        VAProfile,
        VAEntrypoint,
        *mut VAConfigAttrib,
        i32,
    ) -> VAStatus,
    /// `VAStatus vaCreateConfig(VADisplay, VAProfile, VAEntrypoint, VAConfigAttrib*, int, VAConfigID*)`.
    pub va_create_config: unsafe extern "C" fn(
        VADisplay,
        VAProfile,
        VAEntrypoint,
        *mut VAConfigAttrib,
        i32,
        *mut VAConfigID,
    ) -> VAStatus,
    /// `VAStatus vaDestroyConfig(VADisplay, VAConfigID)`.
    pub va_destroy_config: unsafe extern "C" fn(VADisplay, VAConfigID) -> VAStatus,
    /// `VAStatus vaCreateSurfaces(VADisplay, uint32, uint32, uint32, VASurfaceID*, uint32, VASurfaceAttrib*, uint32)`.
    /// The attrib-list parameter is typed as a raw pointer because this
    /// backend always passes NULL (ABI-identical).
    pub va_create_surfaces: unsafe extern "C" fn(
        VADisplay,
        u32,
        u32,
        u32,
        *mut VASurfaceID,
        u32,
        *mut c_void,
        u32,
    ) -> VAStatus,
    /// `VAStatus vaDestroySurfaces(VADisplay, VASurfaceID*, int)`.
    pub va_destroy_surfaces: unsafe extern "C" fn(VADisplay, *mut VASurfaceID, i32) -> VAStatus,
    /// `VAStatus vaCreateContext(VADisplay, VAConfigID, int, int, int, VASurfaceID*, int, VAContextID*)`.
    pub va_create_context: unsafe extern "C" fn(
        VADisplay,
        VAConfigID,
        i32,
        i32,
        i32,
        *mut VASurfaceID,
        i32,
        *mut VAContextID,
    ) -> VAStatus,
    /// `VAStatus vaDestroyContext(VADisplay, VAContextID)`.
    pub va_destroy_context: unsafe extern "C" fn(VADisplay, VAContextID) -> VAStatus,
    /// `VAStatus vaCreateBuffer(VADisplay, VAContextID, VABufferType, uint32, uint32, void*, VABufferID*)`.
    pub va_create_buffer: unsafe extern "C" fn(
        VADisplay,
        VAContextID,
        VABufferType,
        u32,
        u32,
        *mut c_void,
        *mut VABufferID,
    ) -> VAStatus,
    /// `VAStatus vaDestroyBuffer(VADisplay, VABufferID)`.
    pub va_destroy_buffer: unsafe extern "C" fn(VADisplay, VABufferID) -> VAStatus,
    /// `VAStatus vaMapBuffer(VADisplay, VABufferID, void**)`.
    pub va_map_buffer: unsafe extern "C" fn(VADisplay, VABufferID, *mut *mut c_void) -> VAStatus,
    /// `VAStatus vaUnmapBuffer(VADisplay, VABufferID)`.
    pub va_unmap_buffer: unsafe extern "C" fn(VADisplay, VABufferID) -> VAStatus,
    /// `VAStatus vaDeriveImage(VADisplay, VASurfaceID, VAImage*)`.
    pub va_derive_image: unsafe extern "C" fn(VADisplay, VASurfaceID, *mut VAImage) -> VAStatus,
    /// `VAStatus vaDestroyImage(VADisplay, VAImageID)`.
    pub va_destroy_image: unsafe extern "C" fn(VADisplay, VAImageID) -> VAStatus,
    /// `VAStatus vaBeginPicture(VADisplay, VAContextID, VASurfaceID)`.
    pub va_begin_picture: unsafe extern "C" fn(VADisplay, VAContextID, VASurfaceID) -> VAStatus,
    /// `VAStatus vaRenderPicture(VADisplay, VAContextID, VABufferID*, int)`.
    pub va_render_picture:
        unsafe extern "C" fn(VADisplay, VAContextID, *mut VABufferID, i32) -> VAStatus,
    /// `VAStatus vaEndPicture(VADisplay, VAContextID)` (non-blocking submit).
    pub va_end_picture: unsafe extern "C" fn(VADisplay, VAContextID) -> VAStatus,
    /// `VAStatus vaSyncSurface(VADisplay, VASurfaceID)`.
    pub va_sync_surface: unsafe extern "C" fn(VADisplay, VASurfaceID) -> VAStatus,
    /// `const char* vaErrorStr(VAStatus)` — optional diagnostics.
    pub va_error_str: Option<unsafe extern "C" fn(VAStatus) -> *const i8>,
}

impl VaapiLibrary {
    /// dlopen's `path` (an absolute path for tests, or a soname like
    /// `libva.so.2` for production) and resolves every required core
    /// symbol. A missing required symbol means the library is too old or
    /// incompatible: the load fails and the caller falls back to software.
    /// The DRM display factory is resolved separately by [`DrmLibrary`].
    ///
    /// # Errors
    ///
    /// Returns a human-readable reason when the library cannot be opened
    /// or a required symbol cannot be resolved.
    pub fn load(path: &std::ffi::OsStr) -> Result<Self, String> {
        // SAFETY: libloading's own safety contract; `path` comes from the
        // caller-controlled environment (production sonames / test paths).
        let handle = Arc::new(
            unsafe { libloading::Library::new(path) }
                .map_err(|e| format!("cannot open {}: {e}", path.display()))?,
        );

        macro_rules! sym {
            ($name:literal) => {
                // SAFETY: the symbol name is a literal C identifier exported
                // by libva; the fn type below matches the header signature
                // documented at each field. `*symbol` copies the function
                // pointer out of the borrow-checked Symbol wrapper; it stays
                // valid while `_handle` (this struct's dlopen reference) lives.
                unsafe { handle.get::<_>($name.as_bytes()) }
                    .map_err(|e| format!("missing symbol {}: {e}", $name))
                    .map(|symbol| *symbol)?
            };
        }

        Ok(Self {
            va_initialize: sym!("vaInitialize"),
            va_terminate: sym!("vaTerminate"),
            va_max_num_profiles: sym!("vaMaxNumProfiles"),
            va_max_num_entrypoints: sym!("vaMaxNumEntrypoints"),
            va_query_config_profiles: sym!("vaQueryConfigProfiles"),
            va_query_config_entrypoints: sym!("vaQueryConfigEntrypoints"),
            va_get_config_attributes: sym!("vaGetConfigAttributes"),
            va_create_config: sym!("vaCreateConfig"),
            va_destroy_config: sym!("vaDestroyConfig"),
            va_create_surfaces: sym!("vaCreateSurfaces"),
            va_destroy_surfaces: sym!("vaDestroySurfaces"),
            va_create_context: sym!("vaCreateContext"),
            va_destroy_context: sym!("vaDestroyContext"),
            va_create_buffer: sym!("vaCreateBuffer"),
            va_destroy_buffer: sym!("vaDestroyBuffer"),
            va_map_buffer: sym!("vaMapBuffer"),
            va_unmap_buffer: sym!("vaUnmapBuffer"),
            va_derive_image: sym!("vaDeriveImage"),
            va_destroy_image: sym!("vaDestroyImage"),
            va_begin_picture: sym!("vaBeginPicture"),
            va_render_picture: sym!("vaRenderPicture"),
            va_end_picture: sym!("vaEndPicture"),
            va_sync_surface: sym!("vaSyncSurface"),
            // Diagnostics only: an absent vaErrorStr degrades messages to
            // raw status codes instead of failing the load.
            va_error_str: unsafe { handle.get::<_>(b"vaErrorStr") }
                .map(|symbol| *symbol)
                .ok(),
            // Moved last: every symbol above borrows `handle` while it is
            // still owned here; the move into the struct happens after all
            // resolutions complete.
            _handle: handle,
        })
    }

    /// Renders a `VAStatus` as a diagnostic string (uses `vaErrorStr` when
    /// available).
    pub fn status_str(&self, status: VAStatus) -> String {
        if let Some(error_str) = self.va_error_str {
            // SAFETY: vaErrorStr returns a static NUL-terminated string for
            // any VAStatus value; the pointer is checked before use.
            let ptr = unsafe { error_str(status) };
            if !ptr.is_null() {
                if let Ok(text) = unsafe { CStr::from_ptr(ptr) }.to_str() {
                    return format!("{status} ({text})");
                }
            }
        }
        format!("{status}")
    }
}

// ---------------------------------------------------------------------------
// DRM display factory (libva-drm).
// ---------------------------------------------------------------------------

/// The DRM display factory, loaded from the libva DRM backend library.
///
/// On standard Linux `vaGetDisplayDRM` is exported by `libva-drm.so.2`,
/// not by the core `libva.so.2`: in the libva tree the symbol lives in
/// `va/drm/va_drm.c`, which the DRM backend build compiles into its own
/// shared object. Core and DRM backend are therefore two separately
/// dlopen'ed libraries, each keeping its own handle alive for as long as
/// its function pointers are used.
#[derive(Clone)]
pub struct DrmLibrary {
    /// Keeps the dlopen reference alive for the struct's lifetime (and
    /// for every clone's: the `Arc` shares one load).
    _handle: Arc<libloading::Library>,
    /// `VADisplay vaGetDisplayDRM(int fd)` (va/drm/va_drm.h).
    pub va_get_display_drm: unsafe extern "C" fn(i32) -> VADisplay,
}

impl DrmLibrary {
    /// dlopen's `path` (an absolute path for tests, or a soname like
    /// `libva-drm.so.2` for production) and resolves `vaGetDisplayDRM`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable reason when the library cannot be opened
    /// or the symbol cannot be resolved. Loading the core-only
    /// `libva.so.2` as the DRM backend always fails here — the two
    /// libraries are never conflated.
    pub fn load(path: &std::ffi::OsStr) -> Result<Self, String> {
        // SAFETY: libloading's own safety contract; `path` comes from the
        // caller-controlled environment (production sonames / test paths).
        let handle = Arc::new(
            unsafe { libloading::Library::new(path) }
                .map_err(|e| format!("cannot open {}: {e}", path.display()))?,
        );
        // SAFETY: the symbol name is a literal C identifier exported by
        // the libva DRM backend; the fn type matches the va_drm.h
        // signature. `*symbol` copies the function pointer out of the
        // borrow-checked wrapper; it stays valid while `_handle` lives.
        let va_get_display_drm = unsafe { handle.get::<_>(b"vaGetDisplayDRM") }
            .map_err(|e| format!("missing symbol vaGetDisplayDRM in DRM backend: {e}"))
            .map(|symbol| *symbol)?;
        Ok(Self {
            _handle: handle,
            va_get_display_drm,
        })
    }
}
