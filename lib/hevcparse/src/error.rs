//! Error type shared by every parser and state-machine entry point.

/// Everything that can go wrong. All failures are reported through this type;
/// the crate never panics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A bit read ran past the end of the data.
    Overrun,
    /// A syntax element is outside its legal range or the stream is inconsistent.
    Invalid,
    /// A legal but unsupported feature (for example a reserved NAL type).
    Unsupported,
    /// A dimension or count exceeds this crate's fixed capacity.
    TooLarge,
    /// A referenced VPS/SPS/PPS (or the previous slice header) is not available.
    MissingParamSet,
    /// A caller-provided output buffer is too small.
    BufferTooSmall,
    /// The picture cannot be decoded (no leading IRAP, orphan slice).
    NotDecodable,
    /// The DPB has no free frame slot.
    DpbFull,
    /// The output queue is full: the caller did not drain `pop_output`.
    QueueFull,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let s = match self {
            Error::Overrun => "bit reader overrun",
            Error::Invalid => "invalid syntax element",
            Error::Unsupported => "unsupported feature",
            Error::TooLarge => "exceeds fixed capacity",
            Error::MissingParamSet => "missing parameter set",
            Error::BufferTooSmall => "buffer too small",
            Error::NotDecodable => "picture not decodable",
            Error::DpbFull => "dpb full",
            Error::QueueFull => "output queue full",
        };
        f.write_str(s)
    }
}

/// Crate result alias.
pub type Result<T> = core::result::Result<T, Error>;
