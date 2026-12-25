use super::Plugin;

/// An AUv2 effect with matching input and output channel counts.
pub trait AuPlugin: Plugin {
    /// Stable printable four-character vendor code containing an uppercase letter.
    const AU_MANUFACTURER: [u8; 4];
    /// Stable printable four-character effect identifier, unique within the vendor.
    const AU_SUBTYPE: [u8; 4];
}
