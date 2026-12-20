/// Maximum length (in characters) of one element.
///
/// cracamole owns both ends of its Guacamole-style protocol (Rust server,
/// own browser and desktop clients), so this cap is ours to set; it is
/// deliberately not tied to the C `GUAC_INSTRUCTION_MAX_LENGTH` value. The
/// vendored browser parser is length-prefix driven and does not enforce 8192,
/// and the Rust parser here fails an element only once its declared length
/// exceeds this constant (streaming, never pre-allocated). 65536 keeps one
/// element inside a single 64 KiB buffer and leaves room for the large image
/// blobs in `guac_display::MAX_BLOB_BYTES`.
pub const MAX_ELEMENT_LEN: usize = 65536;
/// Maximum number of elements (opcode + args) per instruction. Matches C `GUAC_INSTRUCTION_MAX_ELEMENTS`.
pub const MAX_ELEMENTS: usize = 128;
/// Maximum number of arguments (elements minus the opcode).
pub const MAX_ARGS: usize = MAX_ELEMENTS - 1;
