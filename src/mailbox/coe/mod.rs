mod abort_code;
mod headers;
pub mod services;

use crate::{
    ObjectDescriptionListQuery, ObjectDescriptionListQueryCounts, SubDevice, SubDeviceRef,
    error::{Error, Item, MailboxError, PduError},
    fmt,
    mailbox::{
        MailboxHeader, MailboxType,
        coe::{
            self,
            services::{
                CoeServiceRequest, ObjectDescriptionListRequest, ObjectDescriptionListResponse,
                SdoExpedited, SdoNormal, SdoSegmented,
            },
        },
    },
    pdu_loop::ReceivedPdu,
};
use core::ops::Deref;
use core::{any::type_name, fmt::Debug};
use ethercrab_wire::{
    EtherCrabWireRead, EtherCrabWireReadSized, EtherCrabWireSized, EtherCrabWireWrite,
    EtherCrabWireWriteSized,
};

pub(crate) use headers::{CoeCommand, CoeHeader, CoeService, SdoExpeditedPayload, SdoInfoOpCode};

pub use abort_code::CoeAbortCode;
pub use headers::SubIndex;

/// CanOpen over EtherCAT error.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub enum CoeError {
    /// The mailbox operation was aborted.
    Aborted {
        /// Abort code.
        code: CoeAbortCode,
        /// The address used in the operation.
        address: u16,
        /// The subindex used in the operation.
        sub_index: u8,
    },
    /// Data is too long to fit in the given type.
    TooLong {
        /// The address used in the operation.
        address: u16,
        /// The subindex used in the operation.
        sub_index: u8,
    },
    /// The response to a mailbox action is invalid.
    SdoResponseInvalid {
        /// The address used in the operation.
        address: u16,
        /// The subindex used in the operation.
        sub_index: u8,
    },
    /// SubDevice sent an emergency message.
    Emergency {
        /// Error code.
        error_code: u16,
        /// Error register.
        error_register: u8,
    },
}

impl core::fmt::Display for CoeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Aborted {
                code,
                address,
                sub_index,
            } => write!(f, "{:#06x}:{} aborted: {}", address, sub_index, code),
            Self::TooLong { address, sub_index } => write!(
                f,
                "{:#06x}:{} returned data is too long",
                address, sub_index
            ),
            Self::SdoResponseInvalid { address, sub_index } => write!(
                f,
                "{:#06x}:{} invalid response from device",
                address, sub_index
            ),
            Self::Emergency {
                error_code,
                error_register,
            } => write!(
                f,
                "emergency: code {:#06x}, register {:#04x}",
                error_code, error_register
            ),
        }
    }
}

pub struct Coe<'maindevice, S> {
    subdevice: &'maindevice SubDeviceRef<'maindevice, S>,
}

impl<'maindevice, S> Coe<'maindevice, S>
where
    S: Deref<Target = SubDevice>,
{
    pub fn new(subdevice: &'maindevice SubDeviceRef<'maindevice, S>) -> Self {
        Self { subdevice }
    }

    /// Send a mailbox request, wait for response mailbox to be ready, read response from mailbox
    /// and return as a slice.
    async fn mailbox_write_read<R>(
        &'maindevice self,
        request: R,
    ) -> Result<(R, ReceivedPdu<'maindevice>), Error>
    where
        R: CoeServiceRequest + Debug,
    {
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

        // Send data to SubDevice IN mailbox
        self.subdevice
            .write(write_mailbox.address)
            .with_len(write_mailbox.len)
            .send(self.subdevice.maindevice, &request.pack().as_ref())
            .await?;
        let response = self
            .subdevice
            .wait_for_mailbox_response(&read_mailbox)
            .await?;

        process_read_response(&self.subdevice, request, response)
    }

    /// Handle submitting to mailboxes for the SDO Information service.
    ///
    /// If the subdevice doesn't have the necessary mailboxes, this will return `Ok(None)`.
    ///
    /// Per ETG.1000.5 §6.1.4.1.3.4, this means sending one request and then awaiting many
    /// responses.
    // TODO: make this generic w.r.t. SDO Info header type.
    async fn send_sdo_info_service(
        &self,
        request: coe::services::ObjectDescriptionListRequest,
    ) -> Result<Option<heapless::Vec<u8, { u16::MAX as usize * 2 }>>, Error> {
        let (read_mailbox, write_mailbox) = match self.subdevice.wait_for_mailboxes().await {
            Ok((read, write)) => Ok((read, write)),
            Err(Error::Mailbox(MailboxError::NoReadMailbox | MailboxError::NoWriteMailbox)) => {
                return Ok(None);
            }
            Err(err) => Err(err),
        }?;

        // Send data to SubDevice IN mailbox
        self.subdevice
            .write(write_mailbox.address)
            .with_len(write_mailbox.len)
            .send(self.subdevice.maindevice, &request.pack().as_ref())
            .await?;

        const COE_HEADER_AND_LIST_TYPE_SIZE: usize = 8;

        let mut consumed_list_type = false;
        // The biggest SDO Info request is listing all the available objects,
        // which is u16::MAX * 2 = 0x1fffe bytes big (ETG.1000.6 §5.6.3.3,
        // CiA 301 §7.4.1).
        let mut buf = heapless::Vec::<u8, 0x1fffe>::new();
        loop {
            let mut response = self
                .subdevice
                .wait_for_mailbox_response(&read_mailbox)
                .await?;
            let headers = ObjectDescriptionListResponse::unpack_from_slice(&response)?;
            if headers.sdo_info_header.op_code == SdoInfoOpCode::GetObjectDescriptionListResponse {
                let length = headers.mailbox.length as usize - COE_HEADER_AND_LIST_TYPE_SIZE;
                fmt::trace!(
                    "CoE Info, {} fragments left",
                    headers.sdo_info_header.fragments_left
                );
                response.trim_front(ObjectDescriptionListResponse::PACKED_LEN);
                if !consumed_list_type {
                    response.trim_front(2); // skip over the list type
                    consumed_list_type = true;
                }
                buf.extend_from_slice(&response[..length])
                    .map_err(|_| Error::Internal)?;
                if !headers.sdo_info_header.incomplete {
                    break;
                }
            }
        }
        Ok(Some(buf))
    }

    /// Write a value to the given SDO index (address) and sub-index.
    ///
    /// Note that this method currently only supports expedited SDO downloads (4 bytes maximum).
    pub async fn sdo_write<T>(
        &self,
        index: u16,
        sub_index: impl Into<SubIndex>,
        value: T,
    ) -> Result<(), Error>
    where
        T: EtherCrabWireWrite,
    {
        let sub_index = sub_index.into();

        let counter = self.subdevice.mailbox_counter();

        if value.packed_len() > 4 {
            fmt::error!("Only 4 byte SDO writes or smaller are supported currently.");

            // TODO: Normal SDO download. Only expedited requests for now
            return Err(Error::Internal);
        }

        let mut buf = [0u8; 4];

        value.pack_to_slice(&mut buf)?;

        let request =
            SdoExpedited::download(counter, index, sub_index, buf, value.packed_len() as u8);

        fmt::trace!("CoE download");

        let (_response, _data) = self.mailbox_write_read(request).await?;

        // TODO: Validate reply?

        Ok(())
    }

    /// Write multiple sub-indices of the given SDO.
    ///
    /// This is NOT a complete access write. This method is provided as sugar over individual calls
    /// to [`sdo_write`](SubDeviceRef::sdo_write) and handles setting the SDO length and sub-index
    /// automatically.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use ethercrab::{
    /// #     error::Error, MainDevice, MainDeviceConfig, PduStorage, Timeouts, std::ethercat_now
    /// # };
    /// # static PDU_STORAGE: PduStorage<8, 32> = PduStorage::new();
    /// # let (_tx, _rx, pdu_loop) = PDU_STORAGE.try_split().expect("can only split once");
    /// # let maindevice = MainDevice::new(pdu_loop, Timeouts::default(), MainDeviceConfig::default());
    /// # async {
    /// # let mut group = maindevice
    /// #     .init_single_group::<8, 8>(ethercat_now)
    /// #     .await
    /// #     .expect("Init")
    /// #     .into_pre_op(&maindevice).await.expect("Preop");
    /// let subdevice = group.subdevice(&maindevice, 0).expect("No subdevice!");
    ///
    /// // This is equivalent to...
    /// subdevice.sdo_write_array(0x1c13, &[
    ///     0x1a00u16,
    ///     0x1a02,
    ///     0x1a04,
    ///     0x1a06,
    /// ]).await?;
    ///
    /// // ... this
    /// // subdevice.sdo_write(0x1c13, 0, 0u8).await?;
    /// // subdevice.sdo_write(0x1c13, 1, 0x1a00u16).await?;
    /// // subdevice.sdo_write(0x1c13, 2, 0x1a02u16).await?;
    /// // subdevice.sdo_write(0x1c13, 3, 0x1a04u16).await?;
    /// // subdevice.sdo_write(0x1c13, 4, 0x1a06u16).await?;
    /// // subdevice.sdo_write(0x1c13, 0, 4u8).await?;
    /// # Ok::<(), ethercrab::error::Error>(())
    /// # };
    /// ```
    pub async fn sdo_write_array<T>(&self, index: u16, values: impl AsRef<[T]>) -> Result<(), Error>
    where
        T: EtherCrabWireWrite,
    {
        let values = values.as_ref();

        self.sdo_write(index, 0, 0u8).await?;

        for (i, value) in values.iter().enumerate() {
            // Subindices start from 1
            let i = i + 1;

            self.sdo_write(index, i as u8, value).await?;
        }

        self.sdo_write(index, 0, values.len() as u8).await?;

        Ok(())
    }

    /// Read all sub-indices of the given SDO.
    ///
    /// This method will return an error if the number of sub-indices in the SDO is greater than
    /// `MAX_ENTRIES.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use ethercrab::{
    /// #     error::Error, MainDevice, MainDeviceConfig, PduStorage, Timeouts, std::ethercat_now
    /// # };
    /// # static PDU_STORAGE: PduStorage<8, 32> = PduStorage::new();
    /// # let (_tx, _rx, pdu_loop) = PDU_STORAGE.try_split().expect("can only split once");
    /// # let maindevice = MainDevice::new(pdu_loop, Timeouts::default(), MainDeviceConfig::default());
    /// # async {
    /// # let mut group = maindevice
    /// #     .init_single_group::<8, 8>(ethercat_now)
    /// #     .await
    /// #     .expect("Init")
    /// #     .into_pre_op(&maindevice).await.expect("Preop");
    /// let subdevice = group.subdevice(&maindevice, 0).expect("No subdevice!");
    ///
    /// // Reading the TxPDO assignment
    /// // This is equivalent to...
    /// let values = subdevice.sdo_read_array::<u16, 3>(0x1c13).await?;
    ///
    /// // ... this
    /// // let len: u8 = subdevice.sdo_read(0x1c13, 0).await?;
    /// // let value1: u16 = subdevice.sdo_read(0x1c13, 1).await?;
    /// // let value2: u16 = subdevice.sdo_read(0x1c13, 2).await?;
    /// // let value3: u16 = subdevice.sdo_read(0x1c13, 3).await?;
    ///
    /// # Ok::<(), ethercrab::error::Error>(())
    /// # };
    /// ```
    pub async fn sdo_read_array<T, const MAX_ENTRIES: usize>(
        &self,
        index: u16,
    ) -> Result<heapless::Vec<T, MAX_ENTRIES>, Error>
    where
        T: EtherCrabWireReadSized,
    {
        let len = self.sdo_read::<u8>(index, 0).await?;

        if usize::from(len) > MAX_ENTRIES {
            return Err(Error::Capacity(Item::SdoSubIndex));
        }

        let mut values = heapless::Vec::new();

        for i in 1..=len {
            let value = self.sdo_read::<T>(index, i).await?;
            values.push(value).map_err(|_| Error::Internal)?;
        }

        Ok(values)
    }

    pub(crate) async fn sdo_read_expedited<T>(
        &self,
        index: u16,
        sub_index: impl Into<SubIndex>,
    ) -> Result<T, Error>
    where
        T: SdoExpeditedPayload,
    {
        debug_assert!(
            T::PACKED_LEN <= 4,
            "expedited transfers are up to 4 bytes long, this T is {}",
            T::PACKED_LEN
        );

        let sub_index = sub_index.into();

        let request = SdoNormal::upload(self.subdevice.mailbox_counter(), index, sub_index);

        fmt::trace!("CoE upload {:#06x} {:?}", index, sub_index);

        let (headers, response) = self.mailbox_write_read(request).await?;
        let data: &[u8] = &response;

        // Expedited transfers where the data is 4 bytes or less long, denoted in the SDO header
        // size value.
        if headers.sdo_header.expedited_transfer {
            let data_len = 4usize.saturating_sub(usize::from(headers.sdo_header.size));

            Ok(T::unpack_from_slice(
                data.get(0..data_len).ok_or(Error::Internal)?,
            )?)
        } else {
            Err(Error::Internal)
        }
    }

    /// Read a value from an SDO (Service Data Object) from the given index (address) and sub-index.
    pub async fn sdo_read<T>(&self, index: u16, sub_index: impl Into<SubIndex>) -> Result<T, Error>
    where
        T: EtherCrabWireReadSized,
    {
        let sub_index = sub_index.into();

        let mut storage = T::buffer();
        let buf = storage.as_mut();

        let request = SdoNormal::upload(self.subdevice.mailbox_counter(), index, sub_index);

        fmt::trace!("CoE upload {:#06x} {:?}", index, sub_index);

        let (headers, response) = self.mailbox_write_read(request).await?;
        let data: &[u8] = &response;

        // Expedited transfers where the data is 4 bytes or less long, denoted in the SDO header
        // size value.
        let response_payload = if headers.sdo_header.expedited_transfer {
            let data_len = 4usize.saturating_sub(usize::from(headers.sdo_header.size));

            data.get(0..data_len).ok_or(Error::Internal)?
        }
        // Data is either a normal upload or a segmented upload
        else {
            let data_length = headers.header.length.saturating_sub(0x0a);

            let complete_size = u32::unpack_from_slice(data)?;
            let data = data.get(u32::PACKED_LEN..).ok_or(Error::Internal)?;

            // The provided buffer isn't long enough to contain all mailbox data.
            if complete_size > buf.len() as u32 {
                return Err(Error::Mailbox(MailboxError::TooLong {
                    address: headers.sdo_header.index,
                    sub_index: headers.sdo_header.sub_index,
                }));
            }

            // If it's a normal upload, the response payload is returned in the initial mailbox read
            if complete_size <= u32::from(data_length) {
                data.get(0..usize::from(data_length))
                    .ok_or(Error::Internal)?
            }
            // If it's a segmented upload, we must make subsequent requests to load all segment data
            // from the read mailbox.
            else {
                let mut toggle = false;
                let mut total_len = 0usize;

                loop {
                    let request = SdoSegmented::upload(self.subdevice.mailbox_counter(), toggle);

                    fmt::trace!("CoE upload segmented");

                    let (headers, data) = self.mailbox_write_read(request).await?;

                    // The spec defines the data length as n-3, so we'll just go with that magic
                    // number...
                    let mut chunk_len = usize::from(headers.header.length - 3);

                    // Special case as per spec: Minimum response size is 7 bytes. For smaller
                    // responses, we must remove the number of unused bytes at the end of the
                    // response. Extremely weird.
                    if chunk_len == 7 {
                        chunk_len -= usize::from(headers.sdo_header.segment_data_size);
                    }

                    let data = data.get(0..chunk_len).ok_or(Error::Internal)?;

                    buf.get_mut(total_len..(total_len + chunk_len))
                        .ok_or(Error::Internal)?
                        .copy_from_slice(data);

                    total_len += chunk_len;

                    if headers.sdo_header.is_last_segment {
                        break;
                    }

                    toggle = !toggle;
                }

                buf.get(0..total_len).ok_or(Error::Internal)?
            }
        };

        T::unpack_from_slice(response_payload).map_err(|_| {
            fmt::error!(
                "SDO expedited data decode T: {} (len {}) data {:?} (len {})",
                type_name::<T>(),
                T::PACKED_LEN,
                response_payload,
                response_payload.len()
            );

            Error::Pdu(PduError::Decode)
        })
    }

    /// List out all of the CoE objects' addresses of kind `list_type`.
    ///
    /// For devices without CoE mailboxes, this will return `Ok(None)`.
    pub async fn sdo_info_object_description_list(
        &self,
        list_type: ObjectDescriptionListQuery,
    ) -> Result<Option<heapless::Vec<u16, /* # of u16s */ { u16::MAX as usize + 1 }>>, Error> {
        let request = ObjectDescriptionListRequest::get_object_description_list(
            self.subdevice.mailbox_counter(),
            list_type,
        );
        let Some(response_payload) = self.send_sdo_info_service(request).await? else {
            return Ok(None);
        };

        // The standard recommends to sort this, but I don't think that should be imposed onto the user
        <heapless::Vec<u16, 0x1_0000>>::unpack_from_slice(&response_payload)
            .map_err(|_| {
                fmt::error!(
                    "SDO Info Get OD List (type {}) data {:?} (len {})",
                    list_type,
                    response_payload,
                    response_payload.len()
                );

                Error::Pdu(PduError::Decode)
            })
            .map(Some)
    }

    /// Count how many objects match each [`ObjectDescriptionListQuery`].
    pub async fn sdo_info_object_quantities(
        &self,
    ) -> Result<Option<ObjectDescriptionListQueryCounts>, Error> {
        let request =
            ObjectDescriptionListRequest::get_object_quantities(self.subdevice.mailbox_counter());
        let Some(response_payload) = self.send_sdo_info_service(request).await? else {
            return Ok(None);
        };

        ObjectDescriptionListQueryCounts::unpack_from_slice(&response_payload)
            .map_err(|_| {
                fmt::error!(
                    "SDO Info Get OD List (type Object Quantities) data {:?} (len {})",
                    response_payload,
                    response_payload.len()
                );

                Error::Pdu(PduError::Decode)
            })
            .map(Some)
    }
}

/// Process a mailbox response.
///
/// Split out from other methods so it can be unit tested.
fn process_read_response<'maindevice, R>(
    subdevice: &SubDevice,
    request: R,
    mut response: ReceivedPdu<'maindevice>,
) -> Result<(R, ReceivedPdu<'maindevice>), Error>
where
    R: CoeServiceRequest + Debug,
{
    /// A super generalised version of the various header shapes for responses, extracting only
    /// what we need in this method.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, ethercrab_wire::EtherCrabWireRead)]
    #[wire(bytes = 12)]
    struct HeadersRaw {
        #[wire(bytes = 6)]
        header: MailboxHeader,

        #[wire(bytes = 2)]
        coe_header: CoeHeader,

        #[wire(pre_skip = 5, bits = 3)]
        command: CoeCommand,

        // 9 bytes up to here

        // SAFETY: These fields will be garbage (but not invalid) if the response is NOT an
        // abort transfer request. Use with caution!
        #[wire(bytes = 2)]
        address: u16,
        #[wire(bytes = 1)]
        sub_index: u8,
    }

    let headers = HeadersRaw::unpack_from_slice(&response).inspect_err(|e| {
        fmt::error!("Failed to decode CoE response headers: {}", e,);
    })?;

    if headers.coe_header.service == CoeService::Emergency {
        #[derive(Debug, Copy, Clone, ethercrab_wire::EtherCrabWireRead)]
        #[wire(bytes = 8)]
        struct EmergencyData {
            #[wire(bytes = 2)]
            error_code: u16,
            #[wire(bytes = 1)]
            error_register: u8,
            #[wire(bytes = 5)]
            extra_data: [u8; 5],
        }

        response.trim_front(HeadersRaw::PACKED_LEN);

        let decoded = EmergencyData::unpack_from_slice(&response)?;

        #[cfg(not(feature = "defmt"))]
        fmt::error!(
            "Mailbox emergency code {:#06x}, register {:#04x}, data {:#04x?}",
            decoded.error_code,
            decoded.error_register,
            decoded.extra_data
        );
        #[cfg(feature = "defmt")]
        fmt::error!(
            "Mailbox emergency code {:#06x}, register {:#04x}, data {=[u8]}",
            decoded.error_code,
            decoded.error_register,
            decoded.extra_data
        );

        Err(Error::Mailbox(MailboxError::Emergency {
            error_code: decoded.error_code,
            error_register: decoded.error_register,
        }))
    } else if headers.command == CoeCommand::Abort {
        // ETG 1000.6 §5.6.2.7.1 Table 40
        response.trim_front(HeadersRaw::PACKED_LEN);
        let code = CoeAbortCode::unpack_from_slice(&response)?;

        fmt::error!(
            "Mailbox error for SubDevice {:#06x} (supports complete access: {}): {}",
            subdevice.configured_address(),
            subdevice.config.mailbox.complete_access,
            code
        );

        Err(Error::Mailbox(MailboxError::Aborted {
            code,
            address: headers.address,
            sub_index: headers.sub_index,
        }))
    }
    // Validate that the mailbox response is to the request we just sent
    else if headers.header.mailbox_type != MailboxType::Coe
        || !request.validate_response(headers.address, headers.sub_index)
    {
        fmt::error!(
            "Invalid SDO response. Type: {:?} (expected {:?}), index {}, subindex {}",
            headers.header.mailbox_type,
            MailboxType::Coe,
            headers.address,
            headers.sub_index,
        );

        Err(Error::Mailbox(MailboxError::SdoResponseInvalid {
            address: headers.address,
            sub_index: headers.sub_index,
        }))
    } else {
        let headers = R::unpack_from_slice(&response)?;

        response.trim_front(HeadersRaw::PACKED_LEN);

        Ok((headers, response))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::{marker::PhantomData, ptr::NonNull};

    #[test]
    #[cfg_attr(miri, ignore)]
    fn decode_emergency() {
        // Emergency SDO response
        // Data taken from https://github.com/OpenEtherCATsociety/SOEM/issues/970, packet 14
        let mut pdu_data: [u8; _] = [
            0x42, 0x00, // Header, SDO len 66 bytes
            0x00, 0x00, // Address, always zero for MainDevice-driven comms
            0x00, 0x43, // Priority, mailbox type
            0x00, // Mailbox counter
            0x10, 0x02, 0xe8, 0x01, 0x00, 0x10, 0x01, 0xfe, 0xff, 0x80, 0x64, 0xea, 0xe2, 0x60,
            0x59, 0x00, 0x00, 0x2e, 0x20, 0x52, 0x53, 0x64, 0x6f, 0x52, 0x65, 0x71, 0x20, 0x31,
            0x30, 0x30, 0x30, 0x2f, 0x30, 0x30, 0x20, 0x52, 0x65, 0x73, 0x75, 0x6c, 0x74, 0x20,
            0x30, 0x20, 0x41, 0x62, 0x6f, 0x72, 0x74, 0x20, 0x30, 0x78, 0x30, 0x35, 0x30, 0x34,
            0x30, 0x30, 0x30, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];

        let pdu = ReceivedPdu {
            data_start: NonNull::new(pdu_data.as_mut_ptr()).expect("ptr"),
            len: pdu_data.len(),
            working_counter: 1,
            _storage: PhantomData,
        };

        let subdevice = SubDevice::default();

        // Just make a whatever request
        let request = SdoExpedited::download(0u8, 0x0000, SubIndex::Index(0x00), [0u8; 4], 5);

        assert_eq!(
            process_read_response(&subdevice, request, pdu),
            Err(Error::Mailbox(MailboxError::Emergency {
                error_code: 0x0110,
                error_register: 0xfe
            })),
            "test data should be processed as an emergency response"
        );
    }
}
