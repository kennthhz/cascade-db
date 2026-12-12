//! Bounded, cancel-safe PostgreSQL 18 wire frame encoder and decoder.

pub mod decode;
pub mod encode;

pub use decode::FrameDecoder;
pub use encode::FrameEncoder;

/// Buffer & frame size limits for a single connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameLimits {
    /// Maximum incoming frame length (excluding the 1-byte tag, including the 4-byte length).
    pub max_frame_bytes: usize,
    /// Initial / idle-shrunk buffer capacity.
    pub initial_buf_cap: usize,
    /// Outgoing write buffer high-water mark that triggers a flush.
    pub write_high_water: usize,
}

impl Default for FrameLimits {
    fn default() -> Self {
        Self {
            max_frame_bytes: 64 * 1024 * 1024, // 64 MiB
            initial_buf_cap: 4 * 1024,         // 4 KiB
            write_high_water: 32 * 1024,       // 32 KiB
        }
    }
}
