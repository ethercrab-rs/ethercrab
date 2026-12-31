//! Demonstrate various File over EtherCAT (FoE) operations.

use env_logger::Env;
use ethercrab::{MainDevice, MainDeviceConfig, PduStorage, SubIndex, Timeouts, std::ethercat_now};
use smol::Timer;
use std::{sync::Arc, time::Duration};

/// Maximum number of SubDevices that can be stored. This must be a power of 2 greater than 1.
const MAX_SUBDEVICES: usize = 128;
/// Maximum PDU data payload size - set this to the max PDI size or higher.
const MAX_PDU_DATA: usize = PduStorage::element_size(1100);
/// Maximum number of EtherCAT frames that can be in flight at any one time.
const MAX_FRAMES: usize = 16;
/// Maximum total PDI length.
const PDI_LEN: usize = 64;

static PDU_STORAGE: PduStorage<MAX_FRAMES, MAX_PDU_DATA> = PduStorage::new();

fn main() {
    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();

    let interface = std::env::args()
        .nth(1)
        .expect("Provide network interface as first argument.");

    log::info!("Starting FoE demo on {}...", interface);

    let (tx, rx, pdu_loop) = PDU_STORAGE.try_split().expect("can only split once");

    let maindevice = Arc::new(MainDevice::new(
        pdu_loop,
        Timeouts {
            // wait_loop_delay: Duration::from_millis(1),
            mailbox_echo: Duration::from_millis(100),
            mailbox_response: Duration::from_millis(5000),
            state_transition: Duration::from_millis(5000),
            ..Timeouts::default()
        },
        MainDeviceConfig {
            dc_static_sync_iterations: 0,
            ..MainDeviceConfig::default()
        },
    ));

    smol::block_on(async {
        #[cfg(target_os = "windows")]
        std::thread::spawn(move || {
            ethercrab::std::tx_rx_task_blocking(
                &interface,
                tx,
                rx,
                ethercrab::std::TxRxTaskConfig::default(),
            )
            .expect("TX/RX task")
        });
        #[cfg(not(target_os = "windows"))]
        smol::spawn(
            ethercrab::std::tx_rx_task(
                &interface,
                tx,
                rx,
                ethercrab::std::TxRxTaskConfig::default(),
            )
            .expect("spawn TX/RX task"),
        )
        .detach();

        let mut group = maindevice
            .init_single_group::<MAX_SUBDEVICES, PDI_LEN>(ethercat_now)
            .await
            .expect("Init")
            .into_pre_op(&maindevice)
            .await
            .expect("Preop");

        let mut group = group.into_init(&maindevice).await.expect("init 2");

        log::info!("Discovered {} SubDevices", group.len());

        // Test writes
        group
            .subdevice_in_boot(&maindevice, 0, async |sd| {
                log::info!("Subdevice {} is in BOOT", sd.name());

                // if sd.name() == "CMMT-ST-MP-S0" {
                if sd.name() == "C5-E-1-21" {
                    log::info!("Found {}", sd.name());

                    let filename = "param1";
                    let password = None;

                    // let file = b"hello world this is a file spanning two chunks of writes aaaaaa";
                    // let file = b"hello world this is a file";
                    let file = [0u8; 232];

                    let _ = sd
                        .foe()
                        .write(filename, password, &file[..])
                        .await
                        .inspect_err(|e| log::error!("{}", e));
                } else if sd.name() == "EL3064" {
                    log::info!("Found EL3064");
                } else if sd.name() == "C5-E-1-21" {
                    log::info!("Found C5-E-1-21");
                } else if sd.name() == "EL3004" {
                    log::info!("Found EL3004");
                }

                Ok(())
            })
            .await
            .expect("bootstrap test writes closure");

        // // Test reads
        // group
        //     .subdevice_in_boot(&maindevice, 0, async |sd| {
        //         log::info!("Subdevice {} is in BOOT", sd.name());

        //         let mut buf = vec![0u8; 1024];

        //         if sd.name() == "CMMT-ST-MP-S0" {
        //             log::info!("Found {}", sd.name());

        //             // Manual "CMMT-ST-SW-EN" from <https://www.festo.com/us/en/a/8163946?tab=SUPPORT_PORTAL&documentTypeGroup=USER_DOCUMENTATION&supportPortalTab=3>
        //             // - 3.1.2.1 CiA 402
        //             // - 11.9.5 File Access over EtherCAT (FoE)
        //             //
        //             //   Implies file name is "firmware" for FW, can also load "param{1-4}""
        //             let firmware_version: heapless::String<30> =
        //                 sd.sdo_read(0x2129, 8u8).await.unwrap_or_default();

        //             log::info!("--> Firmware version {:?}", firmware_version);

        //             // let filename = "firmware";
        //             let filename = "param1";
        //             let password = None;

        //             let _ = dbg!(sd.foe().read(filename, password, &mut buf).await);

        //             //

        //             // let subs = [
        //             //     (0x0e_u8, "Storage option: Writing of firmware failed"),
        //             //     (0x10, "Storage option: Reading of firmware failed"),
        //             //     (0x12, "Storage option: Firmware invalid"),
        //             //     (0x14, "Storage option: Firmware incompatible"),
        //             //     (0x16, "Storage option: Firmware save location invalid"),
        //             //     (0x18, "Storage option: Firmware save location empty"),
        //             //     (0x1a, "Storage option: Firmware update not allowed"),
        //             //     (0x1c, "Storage option: Firmware package in use"),
        //             // ];

        //             // for (sub, msg) in subs {
        //             //     let out: u32 = sd.sdo_read(0x2129, sub).await.unwrap_or_default();

        //             //     println!("{:04x} {}: {}", sub, msg, out);
        //             // }
        //         } else if sd.name() == "EL3064" {
        //             log::info!("Found EL3064");

        //             let filename = "whatever";
        //             let password = None;

        //             let _ = sd.foe().read(filename, password, &mut buf).await;
        //         } else if sd.name() == "C5-E-1-21" {
        //             log::info!("Found C5-E-1-21");

        //             let filename = "";
        //             let password = None;

        //             let _ = sd
        //                 .foe()
        //                 .read(filename, password, &mut buf)
        //                 .await
        //                 .inspect_err(|e| log::error!("{}", e));
        //         } else if sd.name() == "EL3004" {
        //             log::info!("Found EL3004");

        //             let filename = "whatever";
        //             let password = None;

        //             let _ = sd.foe().read(filename, password, &mut buf).await;
        //         }

        //         Ok(())
        //     })
        //     .await
        //     .expect("foe closure");

        // let group = group.into_pre_op(&maindevice).await.unwrap();

        // for subdevice in group.iter(&maindevice) {
        //     if subdevice.name() == "EL3004" {
        //         log::info!("Found EL3004. Configuring...");

        //         subdevice.sdo_write(0x1c12, 0, 0u8).await.unwrap();

        //         subdevice
        //             .sdo_write_array(0x1c13, &[0x1a00u16, 0x1a02, 0x1a04, 0x1a06])
        //             .await
        //             .unwrap();
        //     }
        // }

        // let group = group.into_safe_op(&maindevice).await.unwrap();

        // let _group = group
        //     .into_pre_op(&maindevice)
        //     .await
        //     .unwrap()
        //     .into_init(&maindevice)
        //     .await
        //     .unwrap();
    });

    log::info!("Done.");
}
