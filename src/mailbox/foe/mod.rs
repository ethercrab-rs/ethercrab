#![deny(missing_docs)]

mod error;
mod types;

use crate::{
    Command, EtherCrabWireWriteSized, SubDevice, SubDeviceRef,
    error::{Error, Item, MailboxError},
    fmt,
    mailbox::{
        MailboxHeader, MailboxType, Priority,
        foe::types::{AckRequest, DataRequest, FoeHeader, FoeOpcode, ReadRequest, WriteRequest},
    },
};
use core::{num::NonZeroU32, ops::Deref};
use ethercrab_wire::{EtherCrabWireRead, EtherCrabWireSized};

pub use error::{FoeError, FoeErrorCode};

const FILENAME_BUF_LEN: usize = 32usize;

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
        let filename_bytes = filename.as_bytes();
        let mut filename_buf = [0u8; FILENAME_BUF_LEN];

        let buf = filename_buf
            .get_mut(0..filename_bytes.len())
            .ok_or(Error::Capacity(Item::Buffer))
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
            password,
            filename: filename_buf,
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

                    // If mailbox is NOT full, we've read all the data and can exit
                    if mbox_header.length < read_mailbox.len {
                        fmt::debug!(
                            "All FoE data read; got {} out of max {} bytes mailbox payload",
                            mbox_header.length,
                            read_mailbox.len
                        );

                        break;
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

    pub async fn write<'buf>(
        &self,
        filename: &str,
        password: Option<NonZeroU32>,
        mut file: &[u8],
    ) -> Result<usize, Error> {
        let filename_bytes = filename.as_bytes();

        // 0 is no password
        let password = password.map(|p| p.get()).unwrap_or(0);

        let msg = WriteRequest {
            mailbox_header: MailboxHeader {
                length: 0x06 + filename.len() as u16,
                counter: self.subdevice.mailbox_counter(),
                priority: Priority::default(),
                mailbox_type: MailboxType::Foe,
            },
            foe_header: FoeHeader {
                opcode: FoeOpcode::Write,
            },
            password,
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

        self.subdevice
            .maindevice
            .single_pdu_cb(
                Command::fpwr(self.subdevice.configured_address(), write_mailbox.address).into(),
                Some(write_mailbox.len),
                |b| {
                    b.push(msg)?;

                    b.push(filename_bytes)?;

                    Ok(())
                },
            )
            .await?;

        let mut packet_number = 0;
        let mut bytes_written = 0;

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
                FoeOpcode::Ack => {
                    fmt::debug!("Got ACK from SD");

                    let (ack_packet_number, _response) = response.split_at(u32::PACKED_LEN);

                    let ack_packet_number = u32::unpack_from_slice(ack_packet_number)?;

                    if ack_packet_number != packet_number {
                        fmt::error!(
                            "Received invalid FoE packet number {}, expected {}",
                            ack_packet_number,
                            packet_number,
                        );

                        return Err(Error::Foe(FoeError::InvalidPacketNumber));
                    }

                    // We need to wait for the final ACK before exiting the loop, so we check here
                    // AFTER receiving a packet.
                    if file.is_empty() {
                        break;
                    }

                    // Get a chunk the full size of the mailbox, minus any headers we need to send
                    let (chunk, rest) = if let Some((chunk, file)) = file
                        .split_at_checked(usize::from(write_mailbox.len) - DataRequest::PACKED_LEN)
                    {
                        (chunk, file)
                    } else {
                        const EMPTY: &[u8] = &[];

                        (file, EMPTY)
                    };

                    file = rest;

                    bytes_written += chunk.len();

                    packet_number += 1;

                    // Send a DATA request to write the file
                    let msg = DataRequest {
                        mailbox_header: MailboxHeader {
                            // The length of the FoE header and the amount of data we're sending
                            length: 0x06 + chunk.len() as u16,
                            counter: self.subdevice.mailbox_counter(),
                            priority: Priority::default(),
                            mailbox_type: MailboxType::Foe,
                        },
                        foe_header: FoeHeader {
                            opcode: FoeOpcode::Data,
                        },
                        packet_number,
                    };

                    self.subdevice
                        .maindevice
                        .single_pdu_cb(
                            Command::fpwr(
                                self.subdevice.configured_address(),
                                write_mailbox.address,
                            )
                            .into(),
                            Some(write_mailbox.len),
                            |b| {
                                b.push(msg)?;

                                b.push(chunk)?;

                                Ok(())
                            },
                        )
                        .await?;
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
                    todo!("Handle busy responses");
                }
                code => {
                    fmt::error!("FoE read should not get response {:?}", code);

                    return Err(Error::Foe(FoeError::InvalidOpCode));
                }
            }
        }

        Ok(bytes_written)
    }
}
