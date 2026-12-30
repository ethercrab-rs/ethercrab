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
