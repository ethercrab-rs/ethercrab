//! Test that EL3004 can enter BOOTSTRAP state, then go into SAFEOP and back to INIT.
//!
//! - EK1914
//! - EL3004

mod util;

use env_logger::Env;
use ethercrab::{MainDevice, MainDeviceConfig, PduStorage, Timeouts, error::Error};
use std::path::PathBuf;

const MAX_SUBDEVICES: usize = 16;
const MAX_PDU_DATA: usize = PduStorage::element_size(1100);
const MAX_FRAMES: usize = 128;
const PDI_LEN: usize = 128;

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn replay_ek1914_el3004_foe() -> Result<(), Error> {
    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();

    static PDU_STORAGE: PduStorage<MAX_FRAMES, MAX_PDU_DATA> = PduStorage::new();

    let (tx, rx, pdu_loop) = PDU_STORAGE.try_split().expect("can only split once");

    let maindevice = MainDevice::new(
        pdu_loop,
        Timeouts::default(),
        MainDeviceConfig {
            dc_static_sync_iterations: 100,
            ..Default::default()
        },
    );

    let test_name = PathBuf::from(file!())
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .to_string();

    util::spawn_tx_rx(&format!("tests/{test_name}.pcapng"), tx, rx);

    // Read configurations from SubDevice EEPROMs and configure devices.
    let group = maindevice
        .init_single_group::<MAX_SUBDEVICES, PDI_LEN>(|| 0)
        .await
        .expect("Init");

    assert_eq!(group.subdevice(&maindevice, 0)?.name(), "EK1914");
    assert_eq!(group.subdevice(&maindevice, 1)?.name(), "EL3004");

    let mut entered_boot = false;

    group
        .subdevice_in_boot(&maindevice, 1, async |sd| {
            if sd.name() == "EL3004" {
                entered_boot = true;
            }

            Ok(())
        })
        .await
        .expect("foe closure");

    assert!(entered_boot, "EL3004 did not enter BOOT");

    let group = group.into_pre_op(&maindevice).await.expect("INIT -> PREOP");

    for subdevice in group.iter(&maindevice) {
        if subdevice.name() == "EL3004" {
            subdevice.sdo_write(0x1c12, 0, 0u8).await?;
            subdevice
                .sdo_write_array(0x1c13, &[0x1a00u16, 0x1a02, 0x1a04, 0x1a06])
                .await?;
        }
    }

    let group = group
        .into_safe_op(&maindevice)
        .await
        .expect("PREOP -> SAFEOP");

    let _group = group
        .into_pre_op(&maindevice)
        .await
        .expect("SAFEOP -> PREOP")
        .into_init(&maindevice)
        .await
        .expect("PREOP -> INIT");

    Ok(())
}
