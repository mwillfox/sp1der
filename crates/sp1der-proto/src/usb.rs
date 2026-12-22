//! How a host finds the capture interface on the analyzer's USB device.
//!
//! The analyzer is one composite USB device with several interfaces: the
//! vendor-bulk capture interface defined here, CMSIS-DAP v2 for the DUT
//! debug probe, and a CDC UART bridge. CMSIS-DAP v2 is also a
//! vendor-specific (`0xFF`) interface, recognized by "CMSIS-DAP" in its
//! interface string. So hosts must find the capture interface by its full
//! class, subclass and protocol triple, never by interface number or by
//! class alone, and its interface string must not contain "CMSIS-DAP".
//!
//! The WebUSB and Microsoft OS 2.0 descriptors (which let browsers and
//! Windows use the interface without a driver) are defined here when the
//! firmware needs them (M1).

/// USB vendor ID of the analyzer: pid.codes (`0x1209`).
///
/// Provisional, like [`PRODUCT_ID`]: hosts may use the pair to list
/// candidate devices, but must still find the capture interface by its
/// class triple ([`is_capture_interface`]).
pub const VENDOR_ID: u16 = 0x1209;

/// USB product ID of the analyzer.
///
/// Provisional: `0x0001` is a pid.codes test ID, for development only. It
/// is replaced by an allocated product ID before boards are distributed.
pub const PRODUCT_ID: u16 = 0x0001;

/// USB manufacturer string.
pub const MANUFACTURER: &str = "SP1der";

/// USB product string.
pub const PRODUCT: &str = "SP1der analyzer";

/// `bInterfaceClass` of the capture interface: vendor-specific.
pub const CAPTURE_CLASS: u8 = 0xFF;

/// `bInterfaceSubClass` of the capture interface (`'S'`). CMSIS-DAP v2 uses
/// 0, so the two never match each other.
pub const CAPTURE_SUBCLASS: u8 = 0x53;

/// `bInterfaceProtocol` of the capture interface: COBS-framed messages as
/// described in [`frame`](crate::frame). This identifies the framing, not
/// the protocol version, which travels in every frame.
pub const CAPTURE_PROTOCOL: u8 = 0x01;

/// Interface string of the capture interface.
pub const CAPTURE_INTERFACE_NAME: &str = "SP1der capture";

/// Whether an interface with this class triple is the capture interface.
pub fn is_capture_interface(class: u8, subclass: u8, protocol: u8) -> bool {
    (class, subclass, protocol) == (CAPTURE_CLASS, CAPTURE_SUBCLASS, CAPTURE_PROTOCOL)
}
