#![deny(missing_docs)]

use crate::{
    EtherCrabWireWriteSized, RegisterAddress, SubDevice, SubDeviceRef,
    error::Error,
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
    // FIXME: Can't use `Error` due to "ambiguous associated item" error
    ErrorCode = 0x05,
    Busy = 0x06,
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
            FoeErrorCode::NotDefined => f.write_str("Not defined"),
            FoeErrorCode::NotFound => f.write_str("Not found"),
            FoeErrorCode::AccessDenied => f.write_str("Access denied"),
            FoeErrorCode::DiskFull => f.write_str("Disk full"),
            FoeErrorCode::Illegal => f.write_str("Illegal"),
            FoeErrorCode::PacketNumberWrong => f.write_str("Packet number wrong"),
            FoeErrorCode::AlreadyExists => f.write_str("Already exists"),
            FoeErrorCode::NoUser => f.write_str("No user"),
            FoeErrorCode::BootstrapOnly => f.write_str("Bootstrap only"),
            FoeErrorCode::NotBootstrap => f.write_str("Not bootstrap"),
            FoeErrorCode::NoRights => f.write_str("No rights"),
            FoeErrorCode::ProgramError => f.write_str("Program error"),
            FoeErrorCode::Unknown(_) => f.write_str("Unknown"),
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

    pub async fn read(&self, filename: &str, password: Option<NonZeroU32>) -> Result<(), Error> {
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

        let filename_bytes = filename.as_bytes();
        let mut filename_buf = [0u8; 32];

        let buf = filename_buf
            .get_mut(0..filename_bytes.len())
            // FIXME: Error handling
            .expect("Buf too short/filename too long");

        buf.copy_from_slice(filename_bytes);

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

        for _ in 0..2 {
            log::info!("Lewp");

            // Wait for mailbox to be filled with file data, we will get a DATA message back
            let response = self
                .subdevice
                .wait_for_mailbox_response(&read_mailbox)
                .await
                .inspect_err(|e| {
                    log::error!("Wait for mbox response error: {}", e);
                    // })?;
                })
                .unwrap();

            let (mbox_header, response) = response.split_at(MailboxHeader::PACKED_LEN);

            let mbox_header = MailboxHeader::unpack_from_slice(mbox_header)?;

            // TODO: Check if FoE, other validation

            let (foe_header, response) = response.split_at(FoeHeader::PACKED_LEN);

            let foe_header = FoeHeader::unpack_from_slice(foe_header)?;

            dbg!(mbox_header, foe_header);

            if foe_header.opcode == FoeOpcode::ErrorCode {
                let (error_code, rest) = response.split_at(u32::PACKED_LEN);
                let message = &rest[..usize::from(mbox_header.length - 6)];

                // let error_code = u32::unpack_from_slice(error_code)?;

                let error = FoeErrorCode::unpack_from_slice(error_code).unwrap_or_default();

                let message = String::from_utf8_lossy(message);

                log::error!("FoE failed with error code {}: {}", error, message);

                // FIXME: FoE variant on Error::
                return Err(Error::Internal);
            }

            let (packet_number, response) = response.split_at(u32::PACKED_LEN);

            let packet_number = u32::unpack_from_slice(packet_number)?;

            let (payload, _response) =
                response.split_at(usize::from(mbox_header.length) - FoeHeader::PACKED_LEN);

            dbg!(payload);
            dbg!(packet_number);

            println!("{}", String::from_utf8_lossy(payload));

            // TODO: Check packet number has incremented by one in next iter

            // ---

            // We send an ACK, then SubDevice will send anotehr DATA back

            #[derive(Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireReadWrite)]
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

            // dbg!(
            //     self.subdevice
            //         .read(RegisterAddress::AlStatus)
            //         .receive::<u64>(self.subdevice.maindevice)
            //         .await?
            // );

            self.subdevice
                .write(write_mailbox.address)
                .with_len(write_mailbox.len)
                .send(self.subdevice.maindevice, &msg.pack().as_ref())
                .await
                .inspect_err(|e| {
                    log::error!("Write ack error: {}", e);
                })?;

            {
                let write_mailbox_status = self
                    .subdevice
                    .read(RegisterAddress::sync_manager_status(
                        write_mailbox.sync_manager,
                    ))
                    .ignore_wkc()
                    .receive::<crate::sync_manager_channel::Status>(self.subdevice.maindevice)
                    .await?;

                dbg!(write_mailbox_status);
            }

            {
                let read_mailbox_status = self
                    .subdevice
                    .read(RegisterAddress::sync_manager_status(
                        read_mailbox.sync_manager,
                    ))
                    .ignore_wkc()
                    .receive::<crate::sync_manager_channel::Status>(self.subdevice.maindevice)
                    .await?;

                dbg!(read_mailbox_status);
            }

            // for _ in 0..5 {
            //     {
            //         let write_mailbox_status = self
            //             .subdevice
            //             .read(RegisterAddress::sync_manager_status(
            //                 write_mailbox.sync_manager,
            //             ))
            //             .ignore_wkc()
            //             .receive::<crate::sync_manager_channel::Status>(self.subdevice.maindevice)
            //             .await?;

            //         dbg!(write_mailbox_status);
            //     }
            //     {
            //         self.subdevice
            //             .write(write_mailbox.address + write_mailbox.len - 1)
            //             .send(self.subdevice.maindevice, 0u8)
            //             .await?;
            //     }
            //     {
            //         let write_mailbox_status = self
            //             .subdevice
            //             .read(RegisterAddress::sync_manager_status(
            //                 write_mailbox.sync_manager,
            //             ))
            //             .ignore_wkc()
            //             .receive::<crate::sync_manager_channel::Status>(self.subdevice.maindevice)
            //             .await?;

            //         dbg!(write_mailbox_status);
            //     }

            //     self.subdevice.maindevice.timeouts.loop_tick().await;
            // }
        }

        Ok(())
    }
}
