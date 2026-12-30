#![deny(missing_docs)]

use crate::{
    EtherCrabWireWriteSized, SubDevice, SubDeviceRef,
    error::{Error, Item, MailboxError},
    fmt,
    mailbox::{MailboxHeader, MailboxType, Priority},
};
use core::{num::NonZeroU32, ops::Deref};
use ethercrab_wire::{EtherCrabWireRead, EtherCrabWireSized};

/// FoE header as described in ETG1000.6 Table 88 - Table 94.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireReadWrite)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[wire(bytes = 2)]
pub struct FoeHeader {
    #[wire(bytes = 1, post_skip_bytes = 1)]
    opcode: FoeOpcode,
}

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

/// File over EtherCAT error.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub enum FoeError {
    /// The SubDevice produced an FoE error code.
    Error(FoeErrorCode),

    /// An invalid op code for a transaction was returned.
    ///
    /// For example, a read request will not expect a write request in a response from a Subdevice.
    InvalidOpCode,

    /// The FoE packet number incremented after every DATA/ACK pair is not correct.
    ///
    /// This may indicate corruption in the file transfer and appropriate corrective action should
    /// be taken.
    InvalidPacketNumber,
}

impl core::fmt::Display for FoeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            FoeError::Error(code) => write!(f, "code {}", code),
            FoeError::InvalidOpCode => f.write_str("invalid op code"),
            FoeError::InvalidPacketNumber => f.write_str("incorrect packet number for transaction"),
        }
    }
}

/// FoE error code as described in ETG1000.6 Table 93 - Error codes of FoE.
// According to
// <https://infosys.beckhoff.com/english.php?content=../content/1033/tcplclib_tc2_ethercat/57141771.html&id=>,
// we should strip the 0x8000.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireRead)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[wire(bytes = 4)]
#[repr(u32)]
pub enum FoeErrorCode {
    /// Not defined.
    NotDefined = 0x00,
    /// Not found.
    NotFound = 0x01,
    /// Access denied.
    AccessDenied = 0x02,
    /// Disk full.
    DiskFull = 0x03,
    /// Illegal.
    Illegal = 0x04,
    /// Packet number wrong.
    PacketNumberWrong = 0x05,
    /// Already exists.
    AlreadyExists = 0x06,
    /// No user.
    NoUser = 0x07,
    /// Bootstrap only.
    BootstrapOnly = 0x08,
    /// Not Bootstrap.
    NotBootstrap = 0x09,
    /// No rights.
    NoRights = 0x0A,
    /// Program Error.
    ProgramError = 0x0B,
    /// An unknown error code was returned by the SubDevice.
    #[wire(catch_all)]
    Unknown(u32),
}

impl Default for FoeErrorCode {
    fn default() -> Self {
        Self::Unknown(0xdeadbeef)
    }
}

impl core::fmt::Display for FoeErrorCode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let num = u32::from(*self);

        f.write_fmt(format_args!("{:#010x}", num))?;
        f.write_str(": ")?;

        match self {
            FoeErrorCode::NotDefined => f.write_str("not defined"),
            FoeErrorCode::NotFound => f.write_str("not found"),
            FoeErrorCode::AccessDenied => f.write_str("access denied"),
            FoeErrorCode::DiskFull => f.write_str("disk full"),
            FoeErrorCode::Illegal => f.write_str("illegal"),
            FoeErrorCode::PacketNumberWrong => f.write_str("packet number wrong"),
            FoeErrorCode::AlreadyExists => f.write_str("already exists"),
            FoeErrorCode::NoUser => f.write_str("no user"),
            FoeErrorCode::BootstrapOnly => f.write_str("bootstrap only"),
            FoeErrorCode::NotBootstrap => f.write_str("not bootstrap"),
            FoeErrorCode::NoRights => f.write_str("no rights"),
            FoeErrorCode::ProgramError => f.write_str("program error"),
            FoeErrorCode::Unknown(code) => write!(f, "unknown: {:#010x}", code),
        }
    }
}

pub struct Foe<'maindevice, S> {
    subdevice: &'maindevice SubDeviceRef<'maindevice, S>,
}

impl<'maindevice, S> Foe<'maindevice, S>
where
    S: Deref<Target = SubDevice>,
{
    pub fn new(subdevice: &'maindevice SubDeviceRef<'maindevice, S>) -> Self {
        Self { subdevice }
    }

    pub async fn read<'buf>(
        &self,
        filename: &str,
        password: Option<NonZeroU32>,
        out_buf: &'buf mut [u8],
    ) -> Result<&'buf [u8], Error> {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireReadWrite)]
        #[cfg_attr(feature = "defmt", derive(defmt::Format))]
        #[wire(bytes = 36)]
        struct FoeReadHeader {
            password: u32,
            #[wire(bytes = 32)]
            filename: [u8; 32],
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireReadWrite)]
        #[cfg_attr(feature = "defmt", derive(defmt::Format))]
        #[wire(bytes = 44)]
        struct ReadRequest {
            #[wire(bytes = 6)]
            mailbox_header: MailboxHeader,
            #[wire(bytes = 2)]
            foe_header: FoeHeader,
            #[wire(bytes = 36)]
            read_header: FoeReadHeader,
        }

        const FILENAME_BUF_LEN: usize = 32usize;

        let filename_bytes = filename.as_bytes();
        let mut filename_buf = [0u8; FILENAME_BUF_LEN];

        let buf = filename_buf
            .get_mut(0..filename_bytes.len())
            // TODO: Capacity with new Item variant?
            .ok_or(Error::Internal)
            .inspect_err(|_| {
                fmt::error!(
                    "Filename is too long: got {} bytes, max is {}",
                    filename_bytes.len(),
                    FILENAME_BUF_LEN
                );
            })?;

        buf.copy_from_slice(filename_bytes);

        // 0 is no password
        let password = password.map(|p| p.get()).unwrap_or(0);

        let msg = ReadRequest {
            mailbox_header: MailboxHeader {
                length: 0x06 + filename.len() as u16,
                counter: self.subdevice.mailbox_counter(),
                priority: Priority::default(),
                mailbox_type: MailboxType::Foe,
            },
            foe_header: FoeHeader {
                opcode: FoeOpcode::Read,
            },
            read_header: FoeReadHeader {
                password,
                filename: filename_buf,
            },
        };

        let (read_mailbox, write_mailbox) =
            self.subdevice
                .wait_for_mailboxes()
                .await
                .inspect_err(|err| {
                    fmt::error!(
                        "{} {} {}",
                        self.subdevice.configured_address(),
                        self.subdevice.name(),
                        err
                    )
                })?;

        // Send read request
        self.subdevice
            .write(write_mailbox.address)
            .with_len(write_mailbox.len)
            .send(self.subdevice.maindevice, &msg.pack().as_ref())
            .await?;

        let mut prev_packet_number = 0;
        let mut bytes_read = 0;

        // FIXME: This can loop forever
        loop {
            // Wait for mailbox to be filled with file data, we will get a DATA message back
            let response = self
                .subdevice
                .wait_for_mailbox_response(&read_mailbox)
                .await
                .inspect_err(|e| {
                    fmt::error!("Wait for mbox response error: {}", e);
                })?;

            // TODO: Handle BUSY response

            let (mbox_header, response) = response.split_at(MailboxHeader::PACKED_LEN);

            let mbox_header = MailboxHeader::unpack_from_slice(mbox_header)?;

            if mbox_header.mailbox_type != MailboxType::Foe {
                fmt::error!(
                    "Incorrect FoE mailbox response type. Expected FoE, got {:?}",
                    mbox_header.mailbox_type
                );

                return Err(Error::Mailbox(MailboxError::IncorrectProtocol {
                    got: mbox_header.mailbox_type,
                    expected: MailboxType::Foe,
                }));
            }

            let (foe_header, response) = response.split_at(FoeHeader::PACKED_LEN);

            let foe_header = FoeHeader::unpack_from_slice(foe_header)?;

            match foe_header.opcode {
                FoeOpcode::Data => {
                    let (packet_number, response) = response.split_at(u32::PACKED_LEN);

                    let packet_number = u32::unpack_from_slice(packet_number)?;

                    if packet_number != prev_packet_number + 1 {
                        fmt::error!(
                            "Received invalid FoE packet number {}, expected {}",
                            packet_number,
                            prev_packet_number + 1
                        );

                        return Err(Error::Foe(FoeError::InvalidPacketNumber));
                    }

                    prev_packet_number = packet_number;

                    // Get the uploaded file chunk from the rest of the response
                    let (payload, _rest) = response.split_at(
                        usize::from(mbox_header.length).saturating_sub(FoeHeader::PACKED_LEN),
                    );

                    // Push payload chunk into output buffer
                    let buf_chunk = out_buf
                        .get_mut(bytes_read..(bytes_read + payload.len()))
                        .ok_or(Error::Capacity(Item::Buffer))?;

                    buf_chunk.copy_from_slice(payload);

                    bytes_read += payload.len();

                    // TODO: Check if mailbox is full. If IS NOT FULL, push last chunk and exit the
                    // loop. Full check is mbox_header.length == read_mailbox.len

                    // If mailbox is NOT full, we've read all the data and can exit
                    if mbox_header.length < read_mailbox.len {
                        fmt::debug!(
                            "All FoE data read; got {} out of max {} bytes mailbox payload",
                            mbox_header.length,
                            read_mailbox.len
                        );

                        break;
                    }

                    #[derive(
                        Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireWrite,
                    )]
                    #[cfg_attr(feature = "defmt", derive(defmt::Format))]
                    #[wire(bytes = 12)]
                    struct AckRequest {
                        #[wire(bytes = 6)]
                        mailbox_header: MailboxHeader,
                        #[wire(bytes = 2)]
                        foe_header: FoeHeader,
                        packet_number: u32,
                    }

                    let msg = AckRequest {
                        mailbox_header: MailboxHeader {
                            // The length of the FoE header and the ACK packet number
                            length: 0x06,
                            counter: self.subdevice.mailbox_counter(),
                            priority: Priority::default(),
                            mailbox_type: MailboxType::Foe,
                        },
                        foe_header: FoeHeader {
                            opcode: FoeOpcode::Ack,
                        },
                        packet_number,
                    };

                    // We send an ACK, then SubDevice will send another DATA, BUSY, ERROR back which we wait
                    // for at the top of this loop
                    self.subdevice
                        .write(write_mailbox.address)
                        .with_len(write_mailbox.len)
                        .send(self.subdevice.maindevice, msg)
                        .await
                        .inspect_err(|e| {
                            fmt::error!("Write ack error: {}", e);
                        })?;
                }
                FoeOpcode::ErrorCode => {
                    let (error_code, _rest) = response.split_at(u32::PACKED_LEN);
                    // We may want to get a message to display to the user in the future but all
                    // SubDevices tested at time of writing don't return one.
                    // let _message = &rest[..usize::from(mbox_header.length.saturating_sub(6))];

                    let code = FoeErrorCode::unpack_from_slice(error_code).unwrap_or_default();

                    fmt::error!("FoE failed with error code {}", code);

                    return Err(Error::Foe(FoeError::Error(code)));
                }
                FoeOpcode::Busy => {
                    // The examples in ETG1000.5 6.1.6 FoE ASE don't demonstrate busy during a read
                    // but I'm assuming it can happen.
                    todo!("Handle busy responses");
                }
                code => {
                    fmt::error!("FoE read should not get response {:?}", code);

                    return Err(Error::Foe(FoeError::InvalidOpCode));
                }
            }
        }

        out_buf.get(0..bytes_read).ok_or(Error::Internal)
    }
}
