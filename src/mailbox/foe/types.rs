//! FoE message types, or "requests".

use crate::mailbox::MailboxHeader;

/// FoE OpCode as described in ETG1000.6 Table 88 - Table 94.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireReadWrite)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[wire(bytes = 1)]
#[repr(u8)]
pub enum FoeOpcode {
    Read = 0x01,
    Write = 0x02,
    Data = 0x03,
    Ack = 0x04,
    // FIXME: Can't use name `Error` due to "ambiguous associated item" error
    ErrorCode = 0x05,
    Busy = 0x06,
}

/// FoE header as described in ETG1000.6 Table 88 - Table 94.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireReadWrite)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[wire(bytes = 2)]
pub struct FoeHeader {
    #[wire(bytes = 1, post_skip_bytes = 1)]
    pub opcode: FoeOpcode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireReadWrite)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[wire(bytes = 44)]
pub struct ReadRequest {
    #[wire(bytes = 6)]
    pub mailbox_header: MailboxHeader,
    #[wire(bytes = 2)]
    pub foe_header: FoeHeader,
    pub password: u32,
    #[wire(bytes = 32)]
    pub filename: [u8; 32],
}

/// ETG1000.6 5.8.2 Write Request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireReadWrite)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[wire(bytes = 12)]
pub struct WriteRequest {
    #[wire(bytes = 6)]
    pub mailbox_header: MailboxHeader,
    #[wire(bytes = 2)]
    pub foe_header: FoeHeader,
    pub password: u32,
}

/// ETG1000.6 5.8.3 Data Request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireReadWrite)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[wire(bytes = 12)]
pub struct DataRequest {
    #[wire(bytes = 6)]
    pub mailbox_header: MailboxHeader,
    #[wire(bytes = 2)]
    pub foe_header: FoeHeader,
    pub packet_number: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireWrite)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[wire(bytes = 12)]
pub struct AckRequest {
    #[wire(bytes = 6)]
    pub mailbox_header: MailboxHeader,
    #[wire(bytes = 2)]
    pub foe_header: FoeHeader,
    pub packet_number: u32,
}
