use crate::{
    BASE_SUBDEVICE_ADDRESS, MainDeviceConfig, SubDeviceGroup, Timeouts,
    al_control::AlControl,
    al_status_code::AlStatusCode,
    command::Command,
    dc,
    eeprom::types::SyncManager,
    error::{Error, Item},
    fmmu::Fmmu,
    fmt,
    pdi::PdiOffset,
    pdu_loop::{PduLoop, ReceivedPdu},
    register::RegisterAddress,
    subdevice::SubDevice,
    subdevice_group::{self, SubDeviceGroupHandle},
    subdevice_state::SubDeviceState,
    timer_factory::IntoTimeout,
};
use core::{
    cell::UnsafeCell,
    mem::size_of,
    sync::atomic::{AtomicU16, AtomicU32, Ordering},
};
use ethercrab_wire::{EtherCrabWireSized, EtherCrabWireWrite};
use heapless::index_map::FnvIndexMap;

/// The main EtherCAT controller.
///
/// The `MainDevice` is passed by reference to [`SubDeviceGroup`]s to drive their TX/RX methods. It
/// also provides direct access to EtherCAT PDUs like `BRD`, `LRW`, etc.
#[doc(alias = "Client")]
#[doc(alias = "Master")]
#[derive(Debug)]
pub struct MainDevice<'sto> {
    pub(crate) pdu_loop: PduLoop<'sto>,
    /// The total number of discovered subdevices.
    ///
    /// Using an `AtomicU16` here only to satisfy `Sync` requirements, but it's only ever written to
    /// once so its safety is largely unused.
    num_subdevices: AtomicU16,
    /// DC reference clock.
    ///
    /// If no DC subdevices are found, this will be `0`.
    dc_reference_configured_address: AtomicU16,
    /// End of the PDI given to groups so far: a group configured by
    /// [`hot_connect`](MainDevice::hot_connect) starts here, so its logical addresses never overlap
    /// those of a group already exchanging process data.
    pdi_end: AtomicU32,
    pub(crate) timeouts: Timeouts,
    pub(crate) config: MainDeviceConfig,
}

unsafe impl Sync for MainDevice<'_> {}

impl<'sto> MainDevice<'sto> {
    /// Create a new EtherCrab MainDevice.
    pub const fn new(
        pdu_loop: PduLoop<'sto>,
        timeouts: Timeouts,
        config: MainDeviceConfig,
    ) -> Self {
        Self {
            pdu_loop,
            num_subdevices: AtomicU16::new(0),
            dc_reference_configured_address: AtomicU16::new(0),
            pdi_end: AtomicU32::new(0),
            timeouts,
            config,
        }
    }

    /// Write zeroes to every SubDevice's memory in chunks.
    async fn blank_memory<const LEN: usize>(&self, start: impl Into<u16>) -> Result<(), Error> {
        let start = start.into();

        self.pdu_loop
            .pdu_broadcast_zeros(
                start,
                LEN as u16,
                self.timeouts.pdu(),
                self.config.retry_behaviour.retry_count(),
            )
            .await
    }

    // FIXME: When adding a powered on SubDevice to the network, something breaks. Maybe need to reset
    // the configured address? But this broke other stuff so idk...
    async fn reset_subdevices(&self) -> Result<(), Error> {
        fmt::debug!("Beginning reset");

        // Reset SubDevices to init
        Command::bwr(RegisterAddress::AlControl.into())
            .ignore_wkc()
            .send(self, AlControl::reset())
            .await?;

        // Clear FMMUs - see ETG1000.4 Table 57
        // Some devices aren't able to blank the entire region so we loop through all offsets.
        for fmmu_idx in 0..16 {
            self.blank_memory::<{ Fmmu::PACKED_LEN }>(RegisterAddress::fmmu(fmmu_idx))
                .await?;
        }

        // Clear SMs - see ETG1000.4 Table 59
        // Some devices aren't able to blank the entire region so we loop through all offsets.
        for sm_idx in 0..16 {
            self.blank_memory::<{ SyncManager::PACKED_LEN }>(RegisterAddress::sync_manager(sm_idx))
                .await?;
        }

        // Set DC control back to EtherCAT
        self.blank_memory::<{ size_of::<u64>() }>(RegisterAddress::DcSystemTime)
            .await?;
        self.blank_memory::<{ size_of::<u64>() }>(RegisterAddress::DcSystemTimeOffset)
            .await?;
        self.blank_memory::<{ size_of::<u32>() }>(RegisterAddress::DcSystemTimeTransmissionDelay)
            .await?;
        self.blank_memory::<{ size_of::<u32>() }>(RegisterAddress::DcSystemTimeDifference)
            .await?;
        self.blank_memory::<{ size_of::<u8>() }>(RegisterAddress::DcSyncActive)
            .await?;
        self.blank_memory::<{ size_of::<u32>() }>(RegisterAddress::DcSyncStartTime)
            .await?;
        self.blank_memory::<{ size_of::<u32>() }>(RegisterAddress::DcSync0CycleTime)
            .await?;
        self.blank_memory::<{ size_of::<u32>() }>(RegisterAddress::DcSync1CycleTime)
            .await?;

        // ETG1020 Section 22.2.4 defines these initial parameters. The data types are defined in
        // ETG1000.4 Table 60 – Distributed clock local time parameter, helpfully named "Control
        // Loop Parameter 1" to 3.
        //
        // According to ETG1020, we'll use the mode where the DC reference clock is adjusted to the
        // master clock.
        Command::bwr(RegisterAddress::DcControlLoopParam3.into())
            .ignore_wkc()
            .send(self, 0x0c00u16)
            .await?;
        // Must be after param 3 so DC control unit is reset
        Command::bwr(RegisterAddress::DcControlLoopParam1.into())
            .ignore_wkc()
            .send(self, 0x1000u16)
            .await?;

        fmt::debug!("--> Reset complete");

        Ok(())
    }

    /// Detect SubDevices, set their configured station addresses, assign to groups, configure
    /// SubDevices from EEPROM.
    ///
    /// This method will request and wait for all SubDevices to be in `PRE-OP` before returning.
    ///
    /// To transition groups into different states, see [`SubDeviceGroup::into_safe_op`] or
    /// [`SubDeviceGroup::into_op`].
    ///
    /// The `group_filter` closure should return a [`&dyn
    /// SubDeviceGroupHandle`](crate::subdevice_group::SubDeviceGroupHandle) to add the SubDevice
    /// to. All SubDevices must be assigned to a group even if they are unused.
    ///
    /// If a SubDevice cannot or should not be added to a group for some reason (e.g. an
    /// unrecognised SubDevice was detected on the network), an
    /// [`Err(Error::UnknownSubDevice)`](Error::UnknownSubDevice) should be returned.
    ///
    /// `MAX_SUBDEVICES` must be a power of 2 greater than 1.
    ///
    /// Note that the sum of the PDI data length for all [`SubDeviceGroup`]s must not exceed the
    /// value of `MAX_PDU_DATA`.
    ///
    /// # Examples
    ///
    /// ## Multiple groups
    ///
    /// This example groups SubDevices into two different groups.
    ///
    /// ```rust,no_run
    /// use ethercrab::{
    ///     error::Error, std::{ethercat_now, tx_rx_task}, MainDevice, MainDeviceConfig, PduStorage,
    ///     SubDeviceGroup, Timeouts, subdevice_group
    /// };
    ///
    /// const MAX_SUBDEVICES: usize = 2;
    /// const MAX_PDU_DATA: usize = PduStorage::element_size(1100);
    /// const MAX_FRAMES: usize = 16;
    ///
    /// static PDU_STORAGE: PduStorage<MAX_FRAMES, MAX_PDU_DATA> = PduStorage::new();
    ///
    /// /// A custom struct containing two groups to assign SubDevices into.
    /// #[derive(Default)]
    /// struct Groups {
    ///     /// 2 SubDevices, totalling 1 byte of PDI.
    ///     group_1: SubDeviceGroup<2, 1>,
    ///     /// 1 SubDevice, totalling 4 bytes of PDI
    ///     group_2: SubDeviceGroup<1, 4>,
    /// }
    ///
    /// let (_tx, _rx, pdu_loop) = PDU_STORAGE.try_split().expect("can only split once");
    ///
    /// let maindevice = MainDevice::new(pdu_loop, Timeouts::default(), MainDeviceConfig::default());
    ///
    /// # async {
    /// let groups = maindevice
    ///     .init::<MAX_SUBDEVICES, _>(ethercat_now, Groups::default(), |groups: &Groups, subdevice| {
    ///         match subdevice.name() {
    ///             "COUPLER" | "IO69420" => Ok(&groups.group_1),
    ///             "COOLSERVO" => Ok(&groups.group_2),
    ///             _ => Err(Error::UnknownSubDevice),
    ///         }
    ///     },)
    ///     .await
    ///     .expect("Init");
    /// # };
    /// ```
    pub async fn init<const MAX_SUBDEVICES: usize, G>(
        &self,
        now: impl Fn() -> u64 + Copy,
        groups: G,
        mut group_filter: impl for<'g> FnMut(
            &'g G,
            &SubDevice,
        ) -> Result<&'g dyn SubDeviceGroupHandle, Error>,
    ) -> Result<G, Error> {
        // Each SubDevice increments working counter, so we can use it as a total count of
        // SubDevices
        let num_subdevices = self.count_subdevices().await?;

        fmt::debug!("Discovered {} SubDevices", num_subdevices);

        if num_subdevices == 0 {
            fmt::warn!(
                "No SubDevices were discovered. Check NIC device, connections and PDU response timeouts"
            );

            return Ok(groups);
        }

        self.reset_subdevices().await?;

        // This is the only place we store the number of SubDevices, so the ordering can be
        // pretty much anything.
        self.num_subdevices.store(num_subdevices, Ordering::Relaxed);

        let mut subdevices = heapless::Deque::<SubDevice, MAX_SUBDEVICES>::new();

        // Set configured address for all discovered SubDevices
        for subdevice_idx in 0..num_subdevices {
            let configured_address = BASE_SUBDEVICE_ADDRESS.wrapping_add(subdevice_idx);

            Command::apwr(
                subdevice_idx,
                RegisterAddress::ConfiguredStationAddress.into(),
            )
            .send(self, configured_address)
            .await?;
        }

        // Now perform initial configuration for each subdevice. This is done in a separate loop
        // after all configured addresses are set to deal with the case where a powered on SD with a
        // set address is added to the network before init. In this case, two SDs could have the
        // same address which wouldn't have been reset yet when we're half way through a single
        // configuration loop.
        for subdevice_idx in 0..num_subdevices {
            let configured_address = BASE_SUBDEVICE_ADDRESS.wrapping_add(subdevice_idx);

            let subdevice = SubDevice::new(self, subdevice_idx, configured_address).await?;

            subdevices
                .push_back(subdevice)
                .map_err(|_| Error::Capacity(Item::SubDevice))?;
        }

        fmt::debug!("Configuring topology/distributed clocks");

        // Configure distributed clock offsets/propagation delays, perform static drift
        // compensation. We need the SubDevices in a single list so we can read the topology.
        let dc_master = dc::configure_dc(self, subdevices.as_mut_slices().0, now).await?;

        // If there are SubDevices that support distributed clocks, run static drift compensation
        if let Some(dc_master) = dc_master {
            self.dc_reference_configured_address
                .store(dc_master.configured_address(), Ordering::Relaxed);

            dc::run_dc_static_sync(self, dc_master, self.config.dc_static_sync_iterations).await?;
        }

        // This block is to reduce the lifetime of the groups map references
        {
            // A unique list of groups so we can iterate over them and assign consecutive PDIs to each
            // one.
            let mut group_map = FnvIndexMap::<_, _, MAX_SUBDEVICES>::new();

            while let Some(subdevice) = subdevices.pop_front() {
                let group = group_filter(&groups, &subdevice)?;

                // SAFETY: This mutates the internal SubDevice list, so a reference to `group` may not be
                // held over this line.
                unsafe { group.push(subdevice)? };

                group_map
                    .insert(usize::from(group.id()), UnsafeCell::new(group))
                    .map_err(|_| Error::Capacity(Item::Group))?;
            }

            let mut offset = PdiOffset::default();

            for (id, group) in group_map.into_iter() {
                let group = unsafe { *group.get() };

                offset = group.as_ref().into_pre_op(offset, self).await?;

                fmt::debug!("After group ID {} offset: {:?}", id, offset);
            }

            fmt::debug!("Total PDI {} bytes", offset.start_address);

            self.pdi_end.store(offset.start_address, Ordering::Relaxed);
        }

        // Check that all SubDevices reached PRE-OP
        self.wait_for_state(SubDeviceState::PreOp).await?;

        Ok(groups)
    }

    /// Reset one SubDevice, addressed by its position, to INIT and clear its FMMUs, SMs and DC
    /// registers. The per-device counterpart of `reset_subdevices`, which broadcasts.
    async fn reset_subdevice_at(&self, position: u16) -> Result<(), Error> {
        Command::apwr(position, RegisterAddress::AlControl.into())
            .send(self, AlControl::reset())
            .await?;

        for fmmu_idx in 0..16 {
            Command::apwr(position, RegisterAddress::fmmu(fmmu_idx).into())
                .send(self, [0u8; Fmmu::PACKED_LEN])
                .await?;
        }

        for sm_idx in 0..16 {
            Command::apwr(position, RegisterAddress::sync_manager(sm_idx).into())
                .send(self, [0u8; SyncManager::PACKED_LEN])
                .await?;
        }

        for (register, len) in [
            (RegisterAddress::DcSystemTime, size_of::<u64>()),
            (RegisterAddress::DcSystemTimeOffset, size_of::<u64>()),
            (
                RegisterAddress::DcSystemTimeTransmissionDelay,
                size_of::<u32>(),
            ),
            (RegisterAddress::DcSystemTimeDifference, size_of::<u32>()),
            (RegisterAddress::DcSyncActive, size_of::<u8>()),
            (RegisterAddress::DcSyncStartTime, size_of::<u32>()),
            (RegisterAddress::DcSync0CycleTime, size_of::<u32>()),
            (RegisterAddress::DcSync1CycleTime, size_of::<u32>()),
        ] {
            Command::apwr(position, register.into())
                .send(self, &[0u8; 8][..len])
                .await?;
        }

        Command::apwr(position, RegisterAddress::DcControlLoopParam3.into())
            .send(self, 0x0c00u16)
            .await?;
        Command::apwr(position, RegisterAddress::DcControlLoopParam1.into())
            .send(self, 0x1000u16)
            .await?;

        Ok(())
    }

    /// Hot connect: configure SubDevices that appeared at the end of the network after
    /// [`init`](MainDevice::init) (or a previous call of this method), without touching the
    /// SubDevices already configured.
    ///
    /// Nothing is broadcast to the network: SubDevices that are already running, in any state and in
    /// any group, keep their state, their configured address, their FMMUs and SMs and their process
    /// data. Only the new SubDevices, addressed by position, are reset to INIT, given configured
    /// addresses following the existing ones, read from EEPROM, assigned to groups by
    /// `group_filter` and brought into PRE-OP. Their groups get a PDI region after every region given
    /// so far.
    ///
    /// Returns the groups and the number of new SubDevices; `0` when none appeared, in which case
    /// `group_filter` is never called. Only SubDevices appended after the last known position are
    /// supported: a SubDevice that left the network and came back at the same position needs a new
    /// [`init`](MainDevice::init).
    ///
    /// Distributed clocks: when the network has no DC reference (none had DC support, or
    /// [`release_dc_reference`](MainDevice::release_dc_reference) was called), the first new
    /// SubDevice with DC support becomes the reference, the new SubDevices get their offsets and
    /// delays and static drift compensation runs. When a reference already exists, the new
    /// SubDevices are not added to the DC configuration (a warning is logged) and their groups must
    /// not use SYNC0.
    pub async fn hot_connect<const MAX_SUBDEVICES: usize, G>(
        &self,
        now: impl Fn() -> u64 + Copy,
        groups: G,
        mut group_filter: impl for<'g> FnMut(
            &'g G,
            &SubDevice,
        ) -> Result<&'g dyn SubDeviceGroupHandle, Error>,
    ) -> Result<(G, u16), Error> {
        let known = self.num_subdevices.load(Ordering::Relaxed);
        let admitted = self.admit_isolated_tail(known).await?;
        let found = self.count_subdevices().await?;

        if found <= known {
            return Ok((groups, 0));
        }

        if admitted > 0 {
            fmt::debug!("Hot connect: {} isolated SubDevice(s) admitted", admitted);
        }

        fmt::debug!(
            "Hot connect: {} SubDevice(s) after position {}",
            found - known,
            known
        );

        for position in known..found {
            self.reset_subdevice_at(position).await?;
        }

        for position in known..found {
            Command::apwr(position, RegisterAddress::ConfiguredStationAddress.into())
                .send(self, BASE_SUBDEVICE_ADDRESS.wrapping_add(position))
                .await?;
        }

        let mut subdevices = heapless::Deque::<SubDevice, MAX_SUBDEVICES>::new();

        for position in known..found {
            let subdevice = SubDevice::new(
                self,
                position,
                BASE_SUBDEVICE_ADDRESS.wrapping_add(position),
            )
            .await?;

            subdevices
                .push_back(subdevice)
                .map_err(|_| Error::Capacity(Item::SubDevice))?;
        }

        if subdevices.iter().any(|sd| sd.dc_support().any()) {
            if self.dc_ref_address().is_some() {
                // Adding SubDevices to a running DC configuration (propagation delays behind the
                // last known SubDevice) is not supported yet: the new SubDevices are left out of DC
                // and their groups must not use SYNC0. See `release_dc_reference`.
                fmt::warn!("Hot connect: DC reference exists; new SubDevices are not added to DC");
            } else {
                let dc_master =
                    dc::configure_dc_tail(self, subdevices.as_mut_slices().0, now).await?;

                if let Some(dc_master) = dc_master {
                    self.dc_reference_configured_address
                        .store(dc_master.configured_address(), Ordering::Relaxed);

                    dc::run_dc_static_sync(self, dc_master, self.config.dc_static_sync_iterations)
                        .await?;
                }
            }
        }

        {
            let mut group_map = FnvIndexMap::<_, _, MAX_SUBDEVICES>::new();

            while let Some(subdevice) = subdevices.pop_front() {
                let group = group_filter(&groups, &subdevice)?;

                // SAFETY: as in `init`: no reference to `group` is held over this line.
                unsafe { group.push(subdevice)? };

                group_map
                    .insert(usize::from(group.id()), UnsafeCell::new(group))
                    .map_err(|_| Error::Capacity(Item::Group))?;
            }

            let mut offset = PdiOffset {
                start_address: self.pdi_end.load(Ordering::Relaxed),
            };

            for (_id, group) in group_map.into_iter() {
                let group = unsafe { *group.get() };

                // Requests PRE-OP of each SubDevice of the group and waits for it.
                offset = group.as_ref().into_pre_op(offset, self).await?;
            }

            self.pdi_end.store(offset.start_address, Ordering::Relaxed);
        }

        self.num_subdevices.store(found, Ordering::Relaxed);

        self.isolate_tail().await?;

        Ok((groups, found - known))
    }

    /// Forget the SubDevices from `position` to the end of the network, after they left it (power
    /// lost, cable pulled), so that [`hot_connect`](MainDevice::hot_connect) configures them again
    /// when they come back. Nothing is sent to the network.
    ///
    /// The application must drop every group holding a forgotten SubDevice and must not use it
    /// again: their configured addresses are given out again by the next `hot_connect`. When the
    /// distributed clock reference was among them, the network has no reference until a
    /// `hot_connect` sets a new one. The PDI regions of the dropped groups are not reused.
    ///
    /// The port that led to them is left as it is: in "auto close" mode (see
    /// [`isolate_tail`](MainDevice::isolate_tail)) it closed on link loss and keeps a SubDevice that
    /// comes back isolated until `hot_connect` admits it.
    pub fn forget_tail(&self, position: u16) {
        let known = self.num_subdevices.load(Ordering::Relaxed);

        if position >= known {
            return;
        }

        if let Some(reference) = self.dc_ref_address()
            && reference >= BASE_SUBDEVICE_ADDRESS.wrapping_add(position)
        {
            self.release_dc_reference();
        }

        self.num_subdevices.store(position, Ordering::Relaxed);
    }

    /// Give up the current distributed clock reference, so that the next
    /// [`hot_connect`](MainDevice::hot_connect) makes the first new SubDevice with DC support the
    /// reference and configures the new SubDevices behind it.
    ///
    /// Use it when none of the SubDevices configured so far synchronises to the distributed clock
    /// (no SYNC0/SYNC1, no DC time stamps), for example when the network starts with I/O modules only
    /// and drives that need SYNC0 are connected later. Until the next `hot_connect` sets a new
    /// reference, [`SubDeviceGroup::tx_rx_dc`](crate::subdevice_group::SubDeviceGroup::tx_rx_dc) must
    /// not be used.
    pub fn release_dc_reference(&self) {
        self.dc_reference_configured_address
            .store(0, Ordering::Relaxed);
    }

    /// Put the free ports of the last SubDevice into "auto close" loop mode, so that a SubDevice
    /// connected there later stays isolated from the network until
    /// [`hot_connect`](MainDevice::hot_connect) admits it.
    ///
    /// Without this, a port in the default "auto" mode opens as soon as a link appears. A SubDevice
    /// that kept its power while disconnected (cable pulled and plugged back) then still holds the
    /// FMMU configuration it had before: until it is reset, it answers logical datagrams of the
    /// running groups, which corrupts their working counter and lets it read or write their process
    /// data. Call this after [`init`](MainDevice::init); `hot_connect` calls it for the new last
    /// SubDevice. Only a line topology is supported: the free ports of other SubDevices are not
    /// touched.
    pub async fn isolate_tail(&self) -> Result<(), Error> {
        let Some(last) = self.num_subdevices.load(Ordering::Relaxed).checked_sub(1) else {
            return Ok(());
        };

        let control: u32 = Command::aprd(last, RegisterAddress::DlControl.into())
            .receive(self)
            .await?;

        let mut isolated = control;

        for port in 1..=3 {
            // Leave a port forced open by the application ("open", 0b10) alone.
            if matches!(loop_control(control, port), LOOP_AUTO | LOOP_CLOSED) {
                isolated = with_loop_control(isolated, port, LOOP_AUTO_CLOSE);
            }
        }

        if isolated != control {
            Command::apwr(last, RegisterAddress::DlControl.into())
                .send(self, isolated)
                .await?;
        }

        Ok(())
    }

    /// Admit SubDevices waiting behind closed ports at the end of the network, one at a time.
    ///
    /// For each closed port with a physical link on the last SubDevice, the port is opened ("auto
    /// close") and the first datagrams to the SubDevice behind it clear its FMMUs and SMs, before the
    /// running groups' next logical datagrams can be mapped by a stale configuration. Its own free
    /// ports are then closed, so a chain that comes back powered is admitted the same way, one
    /// SubDevice after the other. Returns the number of SubDevices admitted.
    async fn admit_isolated_tail(&self, known: u16) -> Result<u16, Error> {
        let Some(mut boundary) = known.checked_sub(1) else {
            return Ok(0);
        };

        let mut admitted = 0u16;

        while let Some(port) = self.closed_port_with_link(boundary).await? {
            let control: u32 = Command::aprd(boundary, RegisterAddress::DlControl.into())
                .receive(self)
                .await?;

            Command::apwr(boundary, RegisterAddress::DlControl.into())
                .send(self, with_loop_control(control, port, LOOP_AUTO_CLOSE))
                .await?;

            let newcomer = boundary + 1;

            Command::apwr(newcomer, RegisterAddress::fmmu(0).into())
                .send(self, &[0u8; 16 * Fmmu::PACKED_LEN][..])
                .await?;
            Command::apwr(newcomer, RegisterAddress::sync_manager(0).into())
                .send(self, &[0u8; 16 * SyncManager::PACKED_LEN][..])
                .await?;

            let status: u16 = Command::aprd(newcomer, RegisterAddress::DlStatus.into())
                .receive(self)
                .await?;
            let control: u32 = Command::aprd(newcomer, RegisterAddress::DlControl.into())
                .receive(self)
                .await?;

            let mut isolated = control;

            for port in 1..=3 {
                // "Auto close" keeps a port without link closed when a link appears, but leaves a
                // port with link open: those are closed outright until the next round admits them.
                let mode = if status & link_bit(port) != 0 {
                    LOOP_CLOSED
                } else {
                    LOOP_AUTO_CLOSE
                };

                isolated = with_loop_control(isolated, port, mode);
            }

            Command::apwr(newcomer, RegisterAddress::DlControl.into())
                .send(self, isolated)
                .await?;

            admitted += 1;
            boundary = newcomer;
        }

        Ok(admitted)
    }

    /// The first port (in frame processing order 3, 1, 2) of the SubDevice at `position` that has a
    /// physical link but is closed.
    async fn closed_port_with_link(&self, position: u16) -> Result<Option<u16>, Error> {
        let status: u16 = Command::aprd(position, RegisterAddress::DlStatus.into())
            .receive(self)
            .await?;

        Ok([3, 1, 2]
            .into_iter()
            .find(|&port| status & link_bit(port) != 0 && status & loop_closed_bit(port) != 0))
    }

    /// A convenience method to allow the quicker creation of a single group containing all
    /// discovered SubDevices.
    ///
    /// This method will request and wait for all SubDevices to be in `PRE-OP` before returning.
    ///
    /// To transition groups into different states, see [`SubDeviceGroup::into_safe_op`] or
    /// [`SubDeviceGroup::into_op`].
    ///
    /// For multiple groups, see [`MainDevice::init`].
    ///
    /// # Examples
    ///
    /// ## Create a single SubDevice group with no `PREOP -> SAFEOP` configuration
    ///
    /// ```rust,no_run
    /// use ethercrab::{
    ///     error::Error, MainDevice, MainDeviceConfig, PduStorage, Timeouts, std::ethercat_now
    /// };
    ///
    /// const MAX_SUBDEVICES: usize = 2;
    /// const MAX_PDU_DATA: usize = PduStorage::element_size(1100);
    /// const MAX_FRAMES: usize = 16;
    /// const MAX_PDI: usize = 8;
    ///
    /// static PDU_STORAGE: PduStorage<MAX_FRAMES, MAX_PDU_DATA> = PduStorage::new();
    ///
    /// let (_tx, _rx, pdu_loop) = PDU_STORAGE.try_split().expect("can only split once");
    ///
    /// let maindevice = MainDevice::new(pdu_loop, Timeouts::default(), MainDeviceConfig::default());
    ///
    /// # async {
    /// let group = maindevice
    ///     .init_single_group::<MAX_SUBDEVICES, MAX_PDI>(ethercat_now)
    ///     .await
    ///     .expect("Init");
    /// # };
    /// ```
    ///
    /// ## Create a single SubDevice group with `PREOP -> SAFEOP` configuration of SDOs
    ///
    /// ```rust,no_run
    /// use ethercrab::{
    ///     error::Error, MainDevice, MainDeviceConfig, PduStorage, Timeouts, std::ethercat_now
    /// };
    ///
    /// const MAX_SUBDEVICES: usize = 2;
    /// const MAX_PDU_DATA: usize = PduStorage::element_size(1100);
    /// const MAX_FRAMES: usize = 16;
    /// const MAX_PDI: usize = 8;
    ///
    /// static PDU_STORAGE: PduStorage<MAX_FRAMES, MAX_PDU_DATA> = PduStorage::new();
    ///
    /// let (_tx, _rx, pdu_loop) = PDU_STORAGE.try_split().expect("can only split once");
    ///
    /// let maindevice = MainDevice::new(pdu_loop, Timeouts::default(), MainDeviceConfig::default());
    ///
    /// # async {
    /// let mut group = maindevice
    ///     .init_single_group::<MAX_SUBDEVICES, MAX_PDI>(ethercat_now)
    ///     .await
    ///     .expect("Init");
    ///
    /// for subdevice in group.iter(&maindevice) {
    ///     if subdevice.name() == "EL3004" {
    ///         log::info!("Found EL3004. Configuring...");
    ///
    ///         subdevice.sdo_write(0x1c12, 0, 0u8).await?;
    ///         subdevice.sdo_write(0x1c13, 0, 0u8).await?;
    ///
    ///         subdevice.sdo_write(0x1c13, 1, 0x1a00u16).await?;
    ///         subdevice.sdo_write(0x1c13, 2, 0x1a02u16).await?;
    ///         subdevice.sdo_write(0x1c13, 3, 0x1a04u16).await?;
    ///         subdevice.sdo_write(0x1c13, 4, 0x1a06u16).await?;
    ///         subdevice.sdo_write(0x1c13, 0, 4u8).await?;
    ///     }
    /// }
    ///
    /// let mut group = group.into_safe_op(&maindevice).await.expect("PRE-OP -> SAFE-OP");
    /// # Ok::<(), ethercrab::error::Error>(())
    /// # };
    /// ```
    pub async fn init_single_group<const MAX_SUBDEVICES: usize, const MAX_PDI: usize>(
        &self,
        now: impl Fn() -> u64 + Copy,
    ) -> Result<
        SubDeviceGroup<MAX_SUBDEVICES, MAX_PDI, crate::DefaultLock, subdevice_group::PreOp>,
        Error,
    > {
        self.init::<MAX_SUBDEVICES, _>(now, Default::default(), |group, _subdevice| Ok(group))
            .await
    }

    /// Count the number of SubDevices on the network.
    async fn count_subdevices(&self) -> Result<u16, Error> {
        Command::brd(RegisterAddress::Type.into())
            .receive_wkc::<u8>(self)
            .await
    }

    /// Get the number of discovered SubDevices in the EtherCAT network.
    ///
    /// As [`init`](crate::MainDevice::init) runs SubDevice autodetection, it must be called before this
    /// method to get an accurate count.
    pub fn num_subdevices(&self) -> usize {
        usize::from(self.num_subdevices.load(Ordering::Relaxed))
    }

    /// Get the configured address of the designated DC reference subdevice.
    pub(crate) fn dc_ref_address(&self) -> Option<u16> {
        let addr = self.dc_reference_configured_address.load(Ordering::Relaxed);

        if addr > 0 { Some(addr) } else { None }
    }

    /// Wait for all SubDevices on the network to reach a given state.
    pub async fn wait_for_state(&self, desired_state: SubDeviceState) -> Result<(), Error> {
        let num_subdevices = self.num_subdevices.load(Ordering::Relaxed);

        async {
            loop {
                let status = Command::brd(RegisterAddress::AlStatus.into())
                    .with_wkc(num_subdevices)
                    .receive::<AlControl>(self)
                    .await?;

                fmt::trace!("Global AL status {:?}", status);

                if status.error {
                    fmt::error!(
                        "Error occurred transitioning all SubDevices to {:?}",
                        desired_state,
                    );

                    for subdevice_addr in BASE_SUBDEVICE_ADDRESS
                        ..(BASE_SUBDEVICE_ADDRESS + self.num_subdevices() as u16)
                    {
                        let status =
                            Command::fprd(subdevice_addr, RegisterAddress::AlStatusCode.into())
                                .ignore_wkc()
                                .receive::<AlStatusCode>(self)
                                .await
                                .unwrap_or(AlStatusCode::UnspecifiedError);

                        fmt::error!(
                            "--> SubDevice {:#06x} status code {}",
                            subdevice_addr,
                            status
                        );
                    }

                    return Err(Error::StateTransition);
                }

                if status.state == desired_state {
                    break Ok(());
                }

                self.timeouts.loop_tick().await;
            }
        }
        .timeout(self.timeouts.state_transition())
        .await
    }

    #[allow(unused)]
    pub(crate) const fn max_frame_data(&self) -> usize {
        self.pdu_loop.max_frame_data()
    }

    /// Send a single PDU in a frame.
    pub(crate) async fn single_pdu(
        &'sto self,
        command: Command,
        data: impl EtherCrabWireWrite,
        len_override: Option<u16>,
    ) -> Result<ReceivedPdu<'sto>, Error> {
        let mut frame = self.pdu_loop.alloc_frame()?;

        let handle = frame.push_pdu(command, data, len_override)?;

        let frame = frame.mark_sendable(
            &self.pdu_loop,
            self.timeouts.pdu(),
            self.config.retry_behaviour.retry_count(),
        );

        self.pdu_loop.wake_sender();

        frame.await?.first_pdu(handle)
    }

    /// Release the [`PduLoop`] storage **without** resetting it.
    ///
    /// To reset the released `PduLoop`, call [`PduLoop::reset`]. This method does not release the
    /// network TX/RX handles created by e.g.
    /// [`PduStorage::try_split`](crate::PduStorage::try_split) to allow a new `MainDevice` to be
    /// created while reusing an existing network interface. To release the TX and RX handles as
    /// well, call [`release_all`](MainDevice::release_all).
    ///
    /// The application should ensure that no EtherCAT data is in flight when this method is called,
    /// i.e. all frames must have either returned to the MainDevice or timed out. If a frame is
    /// received after this method has been called, the [`PduRx`](crate::PduRx) instance handling
    /// that frame will most likely produce an error as the underlying storage for that frame has
    /// been freed.
    ///
    /// # Safety
    ///
    /// Any groups configured using the previous `MainDevice` instance **must not** be used again
    /// with any `MainDevice`s created with the `PduLoop` returned by this method. The group state
    /// (PDI addresses, offsets, sizes, etc) are only valid with the `MainDevice` the group was
    /// initialised with.
    pub unsafe fn release(mut self) -> PduLoop<'sto> {
        // Clear out any in-use frames.
        self.pdu_loop.reset();

        self.pdu_loop
    }

    /// Release the [`PduLoop`] storage and signal the TX/RX handles to release their resources.
    ///
    /// This method is useful to close down a TX/RX loop and the network interface associated with
    /// it.
    ///
    /// To reuse the TX/RX loop and only free the `PduLoop` for reuse in another `MainDevice`
    /// instance, call [`release`](MainDevice::release).
    ///
    /// The application should ensure that no EtherCAT data is in flight when this method is called,
    /// i.e. all frames must have either returned to the MainDevice or timed out. If a frame is
    /// received after this method has been called, the [`PduRx`](crate::PduRx) instance handling
    /// that frame will most likely produce an error as the underlying storage for that frame has
    /// been freed.
    ///
    /// # Safety
    ///
    /// Any groups configured using the previous `MainDevice` instance **must not** be used again
    /// with any `MainDevice`s created with the `PduLoop` returned by this method. The group state
    /// (PDI addresses, offsets, sizes, etc) are only valid with the `MainDevice` the group was
    /// initialised with.
    pub unsafe fn release_all(mut self) -> PduLoop<'sto> {
        self.pdu_loop.reset_all();

        // Wake the TX/RX loop up so it can check for the stop flag
        self.pdu_loop.wake_sender();

        self.pdu_loop
    }

    /// Tests only: set DC reference device address.
    #[cfg(test)]
    pub(crate) fn for_tests_set_dc_reference_address(&self, addr: u16) {
        self.dc_reference_configured_address
            .store(addr, Ordering::Relaxed);
    }
}

/// DL control loop modes of one port (ETG1000.4 Table 33).
const LOOP_AUTO: u32 = 0b00;
const LOOP_AUTO_CLOSE: u32 = 0b01;
const LOOP_CLOSED: u32 = 0b11;

fn loop_control(control: u32, port: u16) -> u32 {
    (control >> (8 + 2 * port)) & 0b11
}

fn with_loop_control(control: u32, port: u16, mode: u32) -> u32 {
    let shift = 8 + 2 * port;

    (control & !(0b11 << shift)) | (mode << shift)
}

/// DL status: physical link on `port`.
fn link_bit(port: u16) -> u16 {
    1 << (4 + port)
}

/// DL status: `port` is closed (loopback).
fn loop_closed_bit(port: u16) -> u16 {
    1 << (8 + 2 * port)
}

#[cfg(test)]
mod hot_connect_tests {
    use super::*;

    #[test]
    fn loop_control_bits() {
        // DL control read from a running SubDevice: forwarding 1, port 3 closed, ports 0-2 auto.
        let control = 0x0007_c001;

        assert_eq!(loop_control(control, 3), LOOP_CLOSED);
        assert_eq!(loop_control(control, 1), LOOP_AUTO);
        assert_eq!(with_loop_control(control, 1, LOOP_CLOSED), 0x0007_cc01);
        assert_eq!(with_loop_control(control, 1, LOOP_AUTO_CLOSE), 0x0007_c401);
        assert_eq!(with_loop_control(0x0007_cc01, 1, LOOP_AUTO), control);
    }

    #[test]
    fn dl_status_bits() {
        // Port 0 and 1 linked and open, ports 2 and 3 closed without link.
        let status = 0x5a37u16;

        assert_ne!(status & link_bit(1), 0);
        assert_eq!(status & loop_closed_bit(1), 0);
        assert_ne!(status & loop_closed_bit(3), 0);
        assert_eq!(status & link_bit(3), 0);
    }
}
