//! Distributed Clocks (DC).
//!
//! SubDevice propagation time measurement and DC offset calculation documentation can be found in
//! [Hardware Data Sheet Section
//! I](https://download.beckhoff.com/download/document/io/ethercat-development-products/ethercat_esc_datasheet_sec1_technology_2i3.pdf).

use core::num::NonZeroU16;

use crate::{
    MainDevice, SubDeviceRef,
    command::Command,
    error::Error,
    fmt,
    register::RegisterAddress,
    subdevice::{SubDevice, ports::Topology},
};

/// Send a broadcast to all SubDevices to latch in DC receive time, then store it on the SubDevice
/// structs.
async fn latch_dc_times(
    maindevice: &MainDevice<'_>,
    subdevices: &mut [SubDevice],
    whole_network: bool,
) -> Result<(), Error> {
    let num_subdevices_with_dc: usize = subdevices
        .iter()
        .filter(|subdevice| subdevice.dc_support().any())
        .count();

    // Latch receive times into all ports of all SubDevices. On a hot connect the SubDevices already
    // running latch too (harmless: their clocks are untouched), so the working counter is not only
    // that of `subdevices`.
    let latch = Command::bwr(RegisterAddress::DcTimePort0.into());
    let latch = if whole_network {
        latch.with_wkc(num_subdevices_with_dc as u16)
    } else {
        latch.ignore_wkc()
    };
    latch.send(maindevice, 0u32).await?;

    // Read receive times for all SubDevices and store on SubDevice structs
    for subdevice in subdevices
        .iter_mut()
        .filter(|subdevice| subdevice.dc_support().any())
    {
        let mut subdevice =
            SubDeviceRef::new(maindevice, subdevice.configured_address(), subdevice);

        let dc_receive_time = subdevice
            .read(RegisterAddress::DcReceiveTime)
            .ignore_wkc()
            .receive::<u64>(maindevice)
            .await?;

        let [time_p0, time_p1, time_p2, time_p3] = subdevice
            .read(RegisterAddress::DcTimePort0)
            .receive::<[u32; 4]>(maindevice)
            .await
            .inspect_err(|&e| {
                fmt::error!(
                    "Failed to read DC times for SubDevice {:#06x}: {}",
                    subdevice.configured_address(),
                    e
                );
            })?;

        subdevice.dc_receive_time = dc_receive_time;

        fmt::trace!(
            "SubDevice {:#06x} DC receive time {} ns",
            subdevice.configured_address(),
            subdevice.dc_receive_time
        );

        subdevice
            .ports
            .set_receive_times(time_p0, time_p3, time_p1, time_p2);
    }

    Ok(())
}

/// Write DC system time offset and propagation delay to the SubDevice memory.
async fn write_dc_parameters(
    maindevice: &MainDevice<'_>,
    subdevice: &SubDevice,
    dc_system_time: u64,
    now_nanos: u64,
) -> Result<(), Error> {
    let system_time_offset = -(subdevice.dc_receive_time as i64) + now_nanos as i64;

    fmt::trace!(
        "Setting SubDevice {:#06x} system time offset to {} ns (system time is {} ns, DC receive time is {}, now is {} ns)",
        subdevice.configured_address(),
        system_time_offset,
        dc_system_time,
        subdevice.dc_receive_time,
        now_nanos
    );

    Command::fpwr(
        subdevice.configured_address(),
        RegisterAddress::DcSystemTimeOffset.into(),
    )
    .ignore_wkc()
    .send(maindevice, system_time_offset)
    .await?;

    Command::fpwr(
        subdevice.configured_address(),
        RegisterAddress::DcSystemTimeTransmissionDelay.into(),
    )
    .ignore_wkc()
    .send(maindevice, subdevice.propagation_delay)
    .await?;

    Ok(())
}

/// Find the SubDevice parent device in the list of SubDevices before it in the linear topology.
///
/// # Implementation detail
///
/// ## Special case: parent is a branch
///
/// Given the following topology, we want to find the parent device of the LAN9252 (index 5).
/// According to EtherCAT topology rules, the parent device is the EK1100 (index 1), however the
/// SubDevices are discovered in network order (denoted here by `#N`), meaning there is some
/// special behaviour to consider when traversing backwards through the previous nodes before the
/// LAN9252.
///
/// ```text
/// ┌─────────────┐
/// │   Master    │
/// │     #0      │
/// │             │
/// └─────────────┘
///        ▲
///        ║
///        ╚0▶┌────────────┐      ┌────────────┐      ┌────────────┐──┐
///           │   EK1100   │      │   EL2004   │      │   EL3004   │  │
///           │     #1     │◀3══0▶│     #3     │◀3══0▶│     #4     │  │
///           │            │      │            │      │            │  │
///        ╔1▶└────────────┘      └────────────┘      └────────────┘◀─┘
///        ║
///        ║  ┌────────────┐──┐
///        ║  │  LAN9252   │  │
///        ╚0▶│     #5     │  │
///           │            │  │
///           └────────────┘◀─┘
/// ```
fn find_subdevice_parent(
    parents: &[SubDevice],
    subdevice: &SubDevice,
) -> Result<Option<u16>, Error> {
    // No parent if we're first in the network, e.g. the EK1100 in the diagram above
    if parents.is_empty() {
        return Ok(None);
    }

    let mut parents_it = parents.iter().rev();

    if let Some(parent) = parents_it.next() {
        // If the previous parent in the chain is a leaf node in the tree, we need to continue
        // iterating to find the common parent, i.e. the split point.
        //
        // Using the doc example above, say we're at #5, the previous device is #4 which is a
        // `LineEnd`. This means we traverse backwards until we find a `Fork` (the EK1100) and use
        // that as the parent.
        if parent.ports.topology() == Topology::LineEnd {
            // When traversing backwards through LineEnd devices, the split point should be the
            // nearest upstream junction that still has at least one available downstream port.
            // In cascaded junction scenarios (e.g. Fork → Fork → LineEnd → ...), the nearest
            // junction may have all its non-entry ports already assigned to other branches.
            // In that case we must continue upstream until we find a junction with free capacity.
            let split_point = parents_it
                .find(|subdevice| {
                    subdevice.ports.topology().is_junction()
                        && subdevice.ports.has_available_downstream_port()
                })
                .ok_or_else(|| {
                    fmt::error!(
                        "Did not find fork parent for SubDevice {:#06x}",
                        subdevice.configured_address()
                    );

                    Error::Topology
                })?;

            Ok(Some(split_point.index))
        }
        // Otherwise the parent is just the previous node in the tree
        else {
            Ok(Some(parent.index))
        }
    } else {
        fmt::error!(
            "Did not find parent for SubDevice {:#06x}",
            subdevice.configured_address()
        );

        Err(Error::Topology)
    }
}

fn debug_print_ports(subdevice: &SubDevice) {
    let time_p0 = subdevice.ports.0[0].dc_receive_time;
    let time_p3 = subdevice.ports.0[1].dc_receive_time;
    let time_p1 = subdevice.ports.0[2].dc_receive_time;
    let time_p2 = subdevice.ports.0[3].dc_receive_time;
    // Deltas between port receive times
    let d03 = time_p3.saturating_sub(time_p0);
    let d31 = time_p1.saturating_sub(time_p3);
    let d12 = time_p2.saturating_sub(time_p1);
    // let loop_propagation_time = subdevice.ports.total_propagation_time();
    // let child_delay = subdevice.ports.fork_child_delay();
    fmt::debug!(
        "--> Topology {:?}, {}",
        subdevice.ports.topology(),
        subdevice.ports
    );
    fmt::debug!(
        "--> Receive times {} ns ({} ns) {} ({} ns) {} ({} ns) {} (total {})",
        time_p0,
        if subdevice.ports.0[1].active { d03 } else { 0 },
        // d03,
        time_p3,
        if subdevice.ports.0[2].active { d31 } else { 0 },
        // d31,
        time_p1,
        if subdevice.ports.0[3].active { d12 } else { 0 },
        // d12,
        time_p2,
        subdevice.ports.total_propagation_time().unwrap_or(0)
    );
}

/// Calculate and assign a SubDevice's propagation delay, i.e. the time it takes for a packet to
/// reach it when sent from the MainDevice.
#[deny(clippy::arithmetic_side_effects)]
fn configure_subdevice_offsets(
    subdevice: &mut SubDevice,
    parents: &[SubDevice],
    delay_accum: &mut u32,
) {
    // Just for debug
    debug_print_ports(subdevice);

    let parent = subdevice
        .parent_index
        .and_then(|parent_index| parents.iter().find(|parent| parent.index == parent_index));

    let Some(parent) = parent else {
        return;
    };

    let parent_port = fmt::unwrap_opt!(
        parent.ports.port_assigned_to(subdevice),
        "Parent assigned port"
    );

    // The port the MainDevice is connected to on this SubDevice. Must always be entry port.
    let this_port = subdevice.ports.entry_port();

    fmt::debug!(
        "--> Parent ({:?}) {} port {} assigned to {} port {} (SubDevice is child of parent: {:?})",
        parent.ports.topology(),
        parent.name(),
        parent_port.number,
        subdevice.name(),
        this_port.number,
        subdevice.is_child_of(parent)
    );

    let parent_prop_time = parent.ports.total_propagation_time().unwrap_or(0);
    let this_prop_time = subdevice.ports.total_propagation_time().unwrap_or(0);

    let parent_delta = parent_prop_time.saturating_sub(this_prop_time);

    fmt::debug!(
        "--> Parent propagation time {}, my prop. time {} delta {}",
        parent_prop_time,
        this_prop_time,
        parent_delta
    );

    // Divide by two here as the propagation times are for a loop, i.e. out _and back again_. We
    // only want one side of the loop.
    let propagation_delay = match parent.ports.topology() {
        Topology::Passthrough => parent_delta / 2,
        Topology::Fork => {
            if subdevice.is_child_of(parent) {
                let children_loop_time = parent.ports.propagation_time_to(parent_port).unwrap_or(0);

                children_loop_time.saturating_sub(this_prop_time) / 2
            } else {
                parent_delta / 2
            }
        }
        Topology::Cross => {
            if subdevice.is_child_of(parent) {
                let children_loop_time = parent.ports.intermediate_propagation_time_to(parent_port);

                children_loop_time.saturating_sub(this_prop_time) / 2
            } else {
                parent_prop_time.saturating_sub(*delay_accum)
            }
        }
        // A parent of any device cannot have a `LineEnd` topology as it will always have at
        // least 2 ports open (1 for comms to master, 1 to current SubDevice)
        Topology::LineEnd => 0,
    };

    *delay_accum = delay_accum.saturating_add(propagation_delay);

    fmt::debug!(
        "--> Propagation delay {} (delta {}) ns",
        delay_accum,
        propagation_delay,
    );

    subdevice.propagation_delay = *delay_accum;
}

/// Assign parent/child relationships and compute propagation delays for all SubDevices.
#[deny(clippy::arithmetic_side_effects)]
fn assign_parent_relationships(subdevices: &mut [SubDevice]) -> Result<(), Error> {
    let mut delay_accum = 0;

    for i in 0..subdevices.len() {
        let (parents, rest) = subdevices.split_at_mut(i);
        let subdevice = rest.first_mut().ok_or(Error::Internal)?;

        subdevice.parent_index = find_subdevice_parent(parents, subdevice)?;

        fmt::debug!(
            "SubDevice {:#06x} {} DC support {:?}",
            subdevice.configured_address(),
            subdevice.name,
            subdevice.dc_support()
        );

        // If this SubDevice has a parent, find it, then assign the parent's next open port to this
        // SubDevice, establishing the relationship between them by setting the SubDevice index on
        // the parent port.
        if let Some(parent_idx) = subdevice.parent_index {
            let parent =
                fmt::unwrap_opt!(parents.iter_mut().find(|parent| parent.index == parent_idx));

            fmt::unwrap_opt!(
                NonZeroU16::new(subdevice.index)
                    .and_then(|index| parent.ports.assign_next_downstream_port(index)),
                "no free ports on parent"
            );
        }

        if subdevice.dc_support().any() {
            configure_subdevice_offsets(subdevice, parents, &mut delay_accum);
        } else {
            fmt::trace!(
                "--> Skipping DC config for slSubDeviceave {:#06x}: DC not supported",
                subdevice.configured_address()
            );
        }
    }

    // Extremely crude output to generate test cases with. `rustfmt` makes it look nice in the test.
    #[cfg(feature = "std")]
    if option_env!("PRINT_TEST_CASE").is_some() {
        for subdevice in subdevices.iter() {
            let p = subdevice.ports.0;

            let ports = format!(
                "{}, {}, {}, {}, {}, {}, {}, {}",
                p[0].active,
                p[0].dc_receive_time,
                p[1].active,
                p[1].dc_receive_time,
                p[2].active,
                p[2].dc_receive_time,
                p[3].active,
                p[3].dc_receive_time,
            );

            println!(
                r#"SubDevice {{
                index: {},
                configured_address: {:#06x},
                name: "{}".try_into().unwrap(),
                ports: ports(
                    {}
                ),
                dc_receive_time: {},
                ..defaults.clone()
            }},"#,
                subdevice.index,
                subdevice.configured_address(),
                subdevice.name,
                ports,
                subdevice.dc_receive_time,
            );
        }

        for subdevice in subdevices.iter() {
            println!(
                "// Index {}: {} ({:?})",
                subdevice.index,
                subdevice.name(),
                subdevice.ports.topology()
            );

            print!("(");

            print!("[");
            for p in subdevice.ports.0 {
                print!("{:?}, ", p.downstream_to);
            }
            print!("],");

            print!(
                "{:?}, {}, ",
                subdevice.parent_index, subdevice.propagation_delay
            );

            print!("),");

            println!();
        }
    }

    Ok(())
}

/// Configure distributed clocks.
///
/// This method walks through the discovered list of devices and sets the system time offset and
/// transmission delay of each device.
pub(crate) async fn configure_dc<'subdevices>(
    maindevice: &MainDevice<'_>,
    subdevices: &'subdevices mut [SubDevice],
    now: impl Fn() -> u64,
) -> Result<Option<&'subdevices SubDevice>, Error> {
    configure_dc_inner(maindevice, subdevices, now, true).await
}

/// [`configure_dc`] for SubDevices appended by a hot connect: the slice holds only the new
/// SubDevices, the first of them has no parent in it.
pub(crate) async fn configure_dc_tail<'subdevices>(
    maindevice: &MainDevice<'_>,
    subdevices: &'subdevices mut [SubDevice],
    now: impl Fn() -> u64,
) -> Result<Option<&'subdevices SubDevice>, Error> {
    configure_dc_inner(maindevice, subdevices, now, false).await
}

async fn configure_dc_inner<'subdevices>(
    maindevice: &MainDevice<'_>,
    subdevices: &'subdevices mut [SubDevice],
    now: impl Fn() -> u64,
    whole_network: bool,
) -> Result<Option<&'subdevices SubDevice>, Error> {
    latch_dc_times(maindevice, subdevices, whole_network).await?;

    assign_parent_relationships(subdevices)?;

    let first_dc_subdevice = subdevices
        .iter()
        .find(|subdevice| subdevice.dc_support().any());

    if let Some(first_dc_subdevice) = first_dc_subdevice.as_ref() {
        let now_nanos = now();

        for subdevice in subdevices.iter().filter(|sl| sl.dc_support().any()) {
            write_dc_parameters(
                maindevice,
                subdevice,
                first_dc_subdevice.dc_receive_time,
                now_nanos,
            )
            .await?;
        }
    } else {
        fmt::debug!("No SubDevices with DC support found");
    }

    fmt::debug!("Distributed clock config complete");

    Ok(first_dc_subdevice)
}

/// Static drift compensation: send `iterations` FRMW frames to synchronise the network with the
/// reference clock in the designated DC SubDevice.
///
/// This will distributed the System Clock to all SubDevices and allow them to set an initial offset
/// and drift compensation against the reference clock. This does not account for drift over time,
/// but that is handled later by sending FRMW frames in the process data cycle.
///
/// The spec recommends sending ~15000 frames, but this number can be higher or lower depending on
/// whether the application is optimised for startup time or initial synchronisation accuracy. The
/// clocks will align more accurately during OP as long as more FRMW frames are sent, so exact
/// alignment at this stage isn't critical.
pub(crate) async fn run_dc_static_sync(
    maindevice: &MainDevice<'_>,
    dc_reference_subdevice: &SubDevice,
    iterations: u32,
) -> Result<(), Error> {
    fmt::debug!(
        "Performing static drift compensation using SubDevice {:#06x} {} as reference. This can take some time...",
        dc_reference_subdevice.configured_address(),
        dc_reference_subdevice.name
    );

    for _ in 0..iterations {
        Command::frmw(
            dc_reference_subdevice.configured_address(),
            RegisterAddress::DcSystemTime.into(),
        )
        .receive_wkc::<u64>(maindevice)
        .await?;
    }

    fmt::debug!("Static drift compensation complete");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DcSupport,
        subdevice::ports::{Port, Ports, tests::make_ports},
    };

    // A SubDevice in the middle of the chain
    fn ports_passthrough() -> Ports {
        make_ports(true, true, false, false)
    }

    // EK1100 for example, with in/out ports and a bunch of SubDevices connected to it
    fn ports_fork() -> Ports {
        make_ports(true, true, true, false)
    }

    // AX58101 with all 4 ports open (Cross/Junction)
    fn ports_cross() -> Ports {
        make_ports(true, true, true, true)
    }

    // Last SubDevice in the network
    fn ports_eol() -> Ports {
        make_ports(true, false, false, false)
    }

    // Test for topology including an EK1100 that creates a fork in the tree.
    #[test]
    fn parent_is_ek1100() {
        let subdevice_defaults = SubDevice {
            configured_address: 0x0000,
            ports: Ports::default(),
            name: "Default".try_into().unwrap(),
            ..Default::default()
        };

        let parents = [
            SubDevice {
                configured_address: 0x1000,
                ports: ports_passthrough(),
                name: "LAN9252".try_into().unwrap(),
                index: 0,
                ..subdevice_defaults.clone()
            },
            SubDevice {
                configured_address: 0x1100,
                ports: ports_fork(),
                name: "EK1100".try_into().unwrap(),
                index: 1,
                ..subdevice_defaults.clone()
            },
            SubDevice {
                configured_address: 0x2004,
                ports: ports_passthrough(),
                name: "EL2004".try_into().unwrap(),
                index: 2,
                ..subdevice_defaults.clone()
            },
            SubDevice {
                configured_address: 0x3004,
                ports: ports_eol(),
                name: "EL3004".try_into().unwrap(),
                index: 3,
                ..subdevice_defaults.clone()
            },
        ];

        let me = SubDevice {
            configured_address: 0x9252,
            ports: ports_eol(),
            name: "LAN9252".try_into().unwrap(),
            index: 4,
            ..subdevice_defaults
        };

        let parent_index = find_subdevice_parent(&parents, &me);

        assert_eq!(parent_index.unwrap(), Some(1));
    }

    // Two forks in the tree
    #[test]
    fn two_ek1100() {
        let subdevice_defaults = SubDevice {
            configured_address: 0x0000,
            ports: Ports::default(),
            name: "Default".try_into().unwrap(),
            ..Default::default()
        };

        let parents = [
            SubDevice {
                configured_address: 0x1100,
                ports: ports_fork(),
                name: "EK1100".try_into().unwrap(),
                index: 1,
                ..subdevice_defaults.clone()
            },
            SubDevice {
                configured_address: 0x2004,
                ports: ports_passthrough(),
                name: "EL2004".try_into().unwrap(),
                index: 2,
                ..subdevice_defaults.clone()
            },
            SubDevice {
                configured_address: 0x3004,
                ports: ports_eol(),
                name: "EL3004".try_into().unwrap(),
                index: 3,
                ..subdevice_defaults.clone()
            },
            SubDevice {
                configured_address: 0x1100,
                ports: ports_fork(),
                name: "EK1100_2".try_into().unwrap(),
                index: 4,
                ..subdevice_defaults.clone()
            },
            SubDevice {
                configured_address: 0x2004,
                ports: ports_passthrough(),
                name: "EL2828".try_into().unwrap(),
                index: 5,
                ..subdevice_defaults.clone()
            },
            SubDevice {
                configured_address: 0x3004,
                ports: ports_eol(),
                name: "EL2889".try_into().unwrap(),
                index: 6,
                ..subdevice_defaults.clone()
            },
        ];

        let ek1100_2_parents = &parents[0..3];
        let ek1100_2 = &parents[3];

        let el2828_parents = &parents[0..4];
        let el2828 = &parents[4];

        assert_eq!(
            find_subdevice_parent(ek1100_2_parents, ek1100_2).unwrap(),
            Some(1)
        );
        assert_eq!(
            find_subdevice_parent(el2828_parents, el2828).unwrap(),
            Some(ek1100_2.index)
        );
    }

    #[test]
    fn first_in_chain() {
        let subdevice_defaults = SubDevice {
            configured_address: 0x1000,
            ports: Ports::default(),
            name: "Default".try_into().unwrap(),
            ..Default::default()
        };

        let parents = [];

        let me = SubDevice {
            configured_address: 0x1100,
            ports: ports_eol(),
            name: "EK1100".try_into().unwrap(),
            index: 4,
            ..subdevice_defaults
        };

        let parent_index = find_subdevice_parent(&parents, &me);

        assert_eq!(parent_index.unwrap(), None);
    }

    #[test]
    fn p0_p1_times_only() {
        // From EC400 in test rig
        let ports = Ports([
            Port {
                active: true,
                dc_receive_time: 641524306,
                number: 0,
                downstream_to: None,
            },
            Port {
                active: false,
                dc_receive_time: 1413563250,
                number: 1,
                downstream_to: None,
            },
            Port {
                active: false,
                dc_receive_time: 0,
                number: 2,
                downstream_to: None,
            },
            Port {
                active: false,
                dc_receive_time: 0,
                number: 3,
                downstream_to: None,
            },
        ]);

        assert_eq!(ports.topology(), Topology::LineEnd);

        let mut subdevice = SubDevice {
            configured_address: 0x1000,
            ports,
            name: "Default".try_into().unwrap(),
            ..Default::default()
        };

        let parents = [];

        let mut delay_accum = 0u32;

        configure_subdevice_offsets(&mut subdevice, &parents, &mut delay_accum);

        assert_eq!(subdevice.dc_receive_time, 0u64);
    }

    /// Create a ports object with active flags and DC receive times.
    #[allow(clippy::too_many_arguments)]
    fn ports(
        active0: bool,
        t0: u32,
        active3: bool,
        t3: u32,
        active1: bool,
        t1: u32,
        active2: bool,
        t2: u32,
    ) -> Ports {
        let mut ports = Ports::new(active0, active3, active1, active2);

        ports.set_receive_times(t0, t3, t1, t2);

        ports
    }

    // Test that SubDevice parent/child relationships are established, and that propagation delays
    // are computed correctly.
    #[test]
    fn propagation_delay_calc_fork() {
        crate::test_logger();

        let defaults = SubDevice {
            configured_address: 0x999,
            name: "CHANGEME".try_into().unwrap(),
            ports: Ports::default(),
            dc_receive_time: 0,
            index: 0,
            dc_support: DcSupport::Bits64,
            ..SubDevice::default()
        };

        // Input data represents the following topology
        //
        // EK1100
        // --> EK1122
        // --> EL9560
        // EK1914
        // --> EL1008
        let mut subdevices = [
            SubDevice {
                index: 0,
                configured_address: 0x1000,
                name: "EK1100".try_into().unwrap(),
                ports: ports(
                    true, 3380373882, false, 1819436374, true, 3380374482, true, 3380375762,
                ),
                dc_receive_time: 402812332410,
                ..defaults.clone()
            },
            SubDevice {
                index: 1,
                configured_address: 0x1001,
                name: "EK1122".try_into().unwrap(),
                ports: ports(
                    true, 3384116362, false, 1819436374, false, 1717989224, true, 3384116672,
                ),
                dc_receive_time: 402816074890,
                ..defaults.clone()
            },
            SubDevice {
                index: 2,
                configured_address: 0x1002,
                name: "EL9560".try_into().unwrap(),
                ports: ports(
                    true, 3383862982, false, 1819436374, false, 1717989224, false, 0,
                ),
                dc_receive_time: 0,
                ..defaults.clone()
            },
            SubDevice {
                index: 3,
                configured_address: 0x1003,
                name: "EK1914".try_into().unwrap(),
                ports: ports(
                    true, 3373883962, false, 1819436374, true, 3373884272, false, 0,
                ),
                dc_receive_time: 0,
                ..defaults.clone()
            },
            SubDevice {
                index: 4,
                configured_address: 0x1004,
                name: "EL1008".try_into().unwrap(),
                ports: ports(
                    true, 3375060602, false, 1819436374, false, 1717989224, false, 0,
                ),
                dc_receive_time: 0,
                ..defaults.clone()
            },
        ];

        let downstreams = [
            // Index 0: EK1100 (Fork)
            ([None, None, Some(1), Some(3)], None, 0),
            // Index 1: EK1122 (Passthrough)
            ([None, None, None, Some(2)], Some(0), 145),
            // Index 2: EL9560 (LineEnd)
            ([None, None, None, None], Some(1), 300),
            // Index 3: EK1914 (Passthrough)
            ([None, None, Some(4), None], Some(0), 1085),
            // Index 4: EL1008 (LineEnd)
            ([None, None, None, None], Some(3), 1240),
        ];

        let expected = {
            let mut expected = subdevices.clone();

            expected.iter_mut().zip(downstreams).for_each(
                |(subdevice, ([d0, d3, d1, d2], parent_index, propagation_delay))| {
                    subdevice.ports.set_downstreams(d0, d3, d1, d2);

                    subdevice.parent_index = parent_index;
                    subdevice.propagation_delay = propagation_delay;
                },
            );

            expected
        };

        assign_parent_relationships(&mut subdevices).expect("assign");

        pretty_assertions::assert_eq!(subdevices, expected);
    }

    #[test]
    fn propagation_delay_calc_cross() {
        crate::test_logger();

        let defaults = SubDevice {
            configured_address: 0x999,
            name: "CHANGEME".try_into().unwrap(),
            ports: Ports::default(),
            dc_receive_time: 0,
            index: 0,
            dc_support: DcSupport::Bits64,
            ..SubDevice::default()
        };

        let mut subdevices = [
            SubDevice {
                index: 0,
                configured_address: 0x1000,
                name: "EK1100".try_into().unwrap(),
                ports: ports(
                    true, 3493061450, false, 1819436374, true, 3493064460, false, 0,
                ),
                dc_receive_time: 3493061450,
                ..defaults.clone()
            },
            SubDevice {
                index: 1,
                configured_address: 0x1001,
                name: "EK1122".try_into().unwrap(),
                ports: ports(
                    true, 3493293220, true, 3493294570, true, 3493295650, true, 3493295940,
                ),
                dc_receive_time: 3493293220,
                ..defaults.clone()
            },
            SubDevice {
                index: 2,
                configured_address: 0x1002,
                name: "EK1914".try_into().unwrap(),
                ports: ports(
                    true, 3485337450, false, 1819436374, true, 3485337760, false, 0,
                ),
                dc_receive_time: 0,
                ..defaults.clone()
            },
            SubDevice {
                index: 3,
                configured_address: 0x1003,
                name: "EL1008".try_into().unwrap(),
                ports: ports(
                    true, 3488375400, false, 1819436374, false, 1717989224, false, 0,
                ),
                dc_receive_time: 0,
                ..defaults.clone()
            },
            SubDevice {
                index: 4,
                configured_address: 0x1004,
                name: "EK1101".try_into().unwrap(),
                ports: ports(
                    true, 3485087810, false, 1819436374, false, 1717989224, false, 0,
                ),
                dc_receive_time: 3485087810,
                ..defaults.clone()
            },
            SubDevice {
                index: 5,
                configured_address: 0x1005,
                name: "EL9560".try_into().unwrap(),
                ports: ports(
                    true, 3494335890, false, 1819436374, false, 1717989224, false, 0,
                ),
                dc_receive_time: 0,
                ..defaults.clone()
            },
        ];

        let downstreams = [
            // Index 0: EK1100 (Passthrough)
            ([None, None, Some(1), None], None, 0),
            // Index 1: EK1122 (Cross)
            ([None, Some(2), Some(4), Some(5)], Some(0), 145),
            // Index 2: EK1914 (Passthrough)
            ([None, None, Some(3), None], Some(1), 665),
            // Index 3: EL1008 (LineEnd)
            ([None, None, None, None], Some(2), 820),
            // Index 4: EK1101 (LineEnd)
            ([None, None, None, None], Some(1), 2035),
            // Index 5: EL9560 (LineEnd)
            ([None, None, None, None], Some(1), 2720),
        ];

        let expected = {
            let mut expected = subdevices.clone();

            expected.iter_mut().zip(downstreams).for_each(
                |(subdevice, ([d0, d3, d1, d2], parent_index, propagation_delay))| {
                    subdevice.ports.set_downstreams(d0, d3, d1, d2);

                    subdevice.parent_index = parent_index;
                    subdevice.propagation_delay = propagation_delay;
                },
            );

            expected
        };

        assign_parent_relationships(&mut subdevices).expect("assign");

        pretty_assertions::assert_eq!(subdevices, expected);
    }

    #[test]
    fn issue_302() {
        crate::test_logger();

        let defaults = SubDevice {
            configured_address: 0x999,
            name: "CHANGEME".try_into().unwrap(),
            ports: Ports::default(),
            dc_receive_time: 0,
            index: 0,
            dc_support: DcSupport::Bits64,
            ..SubDevice::default()
        };

        let mut subdevices = [
            SubDevice {
                index: 0,
                configured_address: 0x1000,
                name: "EK1100".try_into().unwrap(),
                ports: ports(
                    // Topology Passthrough, ports [ open closed open closed ]
                    // Receive times 2684027691 ns (0 ns) 1819436374 (864592197 ns) 2684028571 (0 ns) 0 (total 880)
                    true, 2684027691, false, 1819436374, true, 2684028571, false, 0,
                ),
                ..defaults.clone()
            },
            SubDevice {
                index: 1,
                configured_address: 0x1001,
                name: "EL2002".try_into().unwrap(),
                ports: ports(
                    // Topology Passthrough, ports [ open closed open closed ]
                    // Receive times 2680777793 ns (0 ns) 1819436374 (861342019 ns) 2680778393 (0 ns) 0 (total 600)
                    true, 2680777793, false, 1819436374, true, 2680778393, false, 0,
                ),
                ..defaults.clone()
            },
            SubDevice {
                index: 2,
                configured_address: 0x1002,
                name: "EL3001".try_into().unwrap(),
                ports: ports(
                    // Topology Passthrough, ports [ open closed open closed ]
                    // Receive times 2675710949 ns (0 ns) 1819436374 (856274885 ns) 2675711259 (0 ns) 0 (total 310)
                    true, 2675710949, false, 1819436374, true, 2675711259, false, 0,
                ),
                ..defaults.clone()
            },
            SubDevice {
                index: 3,
                configured_address: 0x1003,
                name: "EL7041-0052".try_into().unwrap(),
                ports: ports(
                    // Topology Passthrough, ports [ open closed open closed ]
                    // Receive times 2351926151 ns (0 ns) 1819436374 (0 ns) 1717989224 (0 ns) 0 (total 633936927)
                    true, 2351926151, false, 1819436374, true, 1717989224, false, 0,
                ),
                ..defaults.clone()
            },
        ];

        assert_eq!(assign_parent_relationships(&mut subdevices), Ok(()));
    }

    /// Test cascaded Junction (Cross) topology where the nearest upstream Junction
    /// has all its non-entry ports consumed by other branches.
    ///
    /// Topology:
    /// ```text
    /// Master
    ///  │
    ///  └─ 0x1000  Cross (Junction Main)
    ///        ├─ port3 → 0x1001 Cross (Junction Sub)
    ///        │            ├─ port3 → 0x1002 LineEnd (Branch A)
    ///        │            ├─ port1 → 0x1003 LineEnd (Branch B)
    ///        │            └─ port2 → 0x1004 LineEnd (Branch C)
    ///        ├─ port1 → 0x1005 LineEnd (Branch D)
    ///        └─ port2 → 0x1006 LineEnd (Branch E)
    /// ```
    ///
    #[test]
    fn cascaded_junction_topology() {
        crate::test_logger();

        let defaults = SubDevice {
            configured_address: 0x999,
            name: "CHANGEME".try_into().unwrap(),
            ports: Ports::default(),
            dc_receive_time: 0,
            index: 0,
            dc_support: DcSupport::None,
            ..SubDevice::default()
        };

        let mut subdevices = [
            SubDevice {
                index: 0,
                configured_address: 0x1000,
                name: "Junction_Main".try_into().unwrap(),
                ports: ports_cross(),
                ..defaults.clone()
            },
            SubDevice {
                index: 1,
                configured_address: 0x1001,
                name: "Junction_Sub".try_into().unwrap(),
                ports: ports_cross(),
                ..defaults.clone()
            },
            // Branch A (attached to 0x1001 port3)
            SubDevice {
                index: 2,
                configured_address: 0x1002,
                name: "Branch_A_EOL".try_into().unwrap(),
                ports: ports_eol(),
                ..defaults.clone()
            },
            // Branch B (attached to 0x1001 port1)
            SubDevice {
                index: 3,
                configured_address: 0x1003,
                name: "Branch_B_EOL".try_into().unwrap(),
                ports: ports_eol(),
                ..defaults.clone()
            },
            // Branch C (attached to 0x1001 port2) — 0x1001 now has no free ports
            SubDevice {
                index: 4,
                configured_address: 0x1004,
                name: "Branch_C_EOL".try_into().unwrap(),
                ports: ports_eol(),
                ..defaults.clone()
            },
            // Branch D — should be attached to 0x1000, not 0x1001 (which is full)
            SubDevice {
                index: 5,
                configured_address: 0x1005,
                name: "Branch_D_EOL".try_into().unwrap(),
                ports: ports_eol(),
                ..defaults.clone()
            },
            // Branch E — should be attached to 0x1000
            SubDevice {
                index: 6,
                configured_address: 0x1006,
                name: "Branch_E_EOL".try_into().unwrap(),
                ports: ports_eol(),
                ..defaults.clone()
            },
        ];

        let result = assign_parent_relationships(&mut subdevices);

        assert_eq!(
            result,
            Ok(()),
            "cascaded junction topology should resolve successfully"
        );

        // Verify parent assignments
        // 0x1000 (Junction Main) has no parent
        assert_eq!(subdevices[0].parent_index, None);
        // 0x1001 (Junction Sub) parent is 0x1000
        assert_eq!(subdevices[1].parent_index, Some(0));
        // 0x1002-0x1004 (Branches A/B/C) parent is 0x1001
        assert_eq!(subdevices[2].parent_index, Some(1));
        assert_eq!(subdevices[3].parent_index, Some(1));
        assert_eq!(subdevices[4].parent_index, Some(1));
        // 0x1005 (Branch D EOL) parent should be 0x1000 (NOT 0x1001 which is full)
        assert_eq!(subdevices[5].parent_index, Some(0));
        // 0x1006 (Branch E EOL) parent should be 0x1000
        assert_eq!(subdevices[6].parent_index, Some(0));
    }
}
