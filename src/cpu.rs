use std::fs;

use thiserror::Error;

pub const PCI_HOST_BRIDGE_SYSFS_PATH: &str = "/sys/bus/pci/devices/0000:00:00.0";
pub const PCI_VENDOR_ID_INTEL: u16 = 0x8086;
pub const MCHBAR_ENABLE_BIT: u64 = 1;
pub const MCHBAR_PACKAGE_POWER_LIMIT_OFFSET: u64 = 0x59A0;
pub const MCHBAR_PACKAGE_POWER_LIMIT_SIZE: usize = 8;

pub const MCHBAR_ADDRESS_MASK_39_15: u64 = ((1u64 << 39) - 1) & !((1u64 << 15) - 1);
pub const MCHBAR_ADDRESS_MASK_39_17: u64 = ((1u64 << 39) - 1) & !((1u64 << 17) - 1);
pub const MCHBAR_ADDRESS_MASK_42_17: u64 = ((1u64 << 42) - 1) & !((1u64 << 17) - 1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CpuId {
    pub family: u32,
    pub model: u32,
    pub stepping: u32,
}

#[derive(Debug, Error)]
pub enum CpuError {
    #[error("unable to read /proc/cpuinfo: {0}")]
    ReadFailed(#[from] std::io::Error),

    #[error("unable to parse '{field}' from /proc/cpuinfo")]
    MissingOrInvalidField { field: &'static str },

    #[error("this tool is designed for Intel CPUs only (detected vendor '{vendor}')")]
    UnsupportedVendor { vendor: String },

    #[error(
        "your CPU model (family={family}, model={model}, stepping={stepping}) is not in the supported Intel CPU list (use --force to bypass)"
    )]
    UnsupportedModel {
        family: u32,
        model: u32,
        stepping: u32,
    },
}

pub fn detect_cpu() -> Result<(CpuId, &'static str), CpuError> {
    let content = fs::read_to_string("/proc/cpuinfo")?;
    detect_cpu_from_str(&content)
}

pub fn detect_cpu_from_str(cpuinfo: &str) -> Result<(CpuId, &'static str), CpuError> {
    let mut vendor_id: Option<&str> = None;
    let mut family: Option<u32> = None;
    let mut model: Option<u32> = None;
    let mut stepping: Option<u32> = None;

    let mut seen_fields = false;
    for line in cpuinfo.lines() {
        if line.trim().is_empty() {
            if seen_fields {
                break;
            }
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once(':') else {
            continue;
        };
        seen_fields = true;
        let key = raw_key.trim();
        let val = raw_val.trim();
        match key {
            "vendor_id" => vendor_id = Some(val),
            "cpu family" => family = val.parse().ok(),
            "model" => model = val.parse().ok(),
            "stepping" => stepping = val.parse().ok(),
            _ => {}
        }
    }

    let vendor = vendor_id.ok_or(CpuError::MissingOrInvalidField { field: "vendor_id" })?;
    if vendor != "GenuineIntel" {
        return Err(CpuError::UnsupportedVendor {
            vendor: vendor.to_owned(),
        });
    }

    let cpuid = CpuId {
        family: family.ok_or(CpuError::MissingOrInvalidField {
            field: "cpu family",
        })?,
        model: model.ok_or(CpuError::MissingOrInvalidField { field: "model" })?,
        stepping: stepping.ok_or(CpuError::MissingOrInvalidField { field: "stepping" })?,
    };

    let arch_name = lookup_cpu_name(cpuid).ok_or(CpuError::UnsupportedModel {
        family: cpuid.family,
        model: cpuid.model,
        stepping: cpuid.stepping,
    })?;

    Ok((cpuid, arch_name))
}

pub const fn uses_fixed_dram_energy_unit(cpuid: CpuId) -> bool {
    cpuid.family == 6 && matches!(cpuid.model, 63 | 79 | 85 | 86 | 87)
}

pub const fn lookup_cpu_name(cpuid: CpuId) -> Option<&'static str> {
    match (cpuid.family, cpuid.model, cpuid.stepping) {
        (6, 26, 1) => Some("Nehalem"),
        (6, 26, 2) => Some("Nehalem-EP"),
        (6, 26, 4) => Some("Bloomfield"),
        (6, 28, 2) => Some("Silverthorne"),
        (6, 28, 10) => Some("PineView"),
        (6, 29, 0) => Some("Dunnington-6C"),
        (6, 29, 1) => Some("Dunnington"),
        (6, 30, 0) => Some("Lynnfield"),
        (6, 30, 5) => Some("Lynnfield_CPUID"),
        (6, 31, 1) => Some("Auburndale"),
        (6, 37, 2) => Some("Clarkdale"),
        (6, 37, 5) => Some("Arrandale"),
        (6, 38, 1) => Some("TunnelCreek"),
        (6, 39, 2) => Some("Medfield"),
        (6, 42, 2 | 6) => Some("SandyBridge"),
        (6, 42, 7) => Some("Sandy Bridge-DT"),
        (6, 44, 1) => Some("Westmere-EP"),
        (6, 44, 2) => Some("Gulftown"),
        (6, 45, 5) => Some("Sandy Bridge-EP"),
        (6, 45, 6) => Some("Sandy Bridge-E"),
        (6, 46, 4..=6) => Some("Beckton"),
        (6, 47, 2) => Some("Eagleton"),
        (6, 53, 1) => Some("Cloverview"),
        (6, 54, 1) => Some("Cedarview-D"),
        (6, 54, 9) => Some("Centerton"),
        (6, 55, 3) => Some("Bay Trail-D"),
        (6, 55, 8) => Some("Silvermont"),
        (6, 58, 9) => Some("Ivy Bridge-DT"),
        (6, 60, 3) => Some("Haswell-DT"),
        (6, 61, 4) => Some("Broadwell-U"),
        (6, 62, 3) => Some("IvyBridgeEP"),
        (6, 62, 4) => Some("Ivy Bridge-E"),
        (6, 63, 2) => Some("Haswell-EP"),
        (6, 69, 1) => Some("HaswellULT"),
        (6, 70, 1) => Some("Crystal Well-DT"),
        (6, 71, 1) => Some("Broadwell-H"),
        (6, 76, 3) => Some("Braswell"),
        (6, 77, 8) => Some("Avoton"),
        (6, 78, 3) => Some("Skylake"),
        (6, 79, 1) => Some("BroadwellE"),
        (6, 85, 4) => Some("SkylakeXeon"),
        (6, 85, 6) => Some("CascadeLakeSP"),
        (6, 85, 7) => Some("CascadeLakeXeon2"),
        (6, 86, 2 | 4) => Some("BroadwellDE"),
        (6, 87, 0 | 1) => Some("KnightsLanding"),
        (6, 90, 0) => Some("Moorefield"),
        (6, 92, 9) => Some("Apollo Lake"),
        (6, 93, 1) => Some("SoFIA"),
        (6, 94, 0) => Some("Skylake"),
        (6, 94, 3) => Some("Skylake-S"),
        (6, 95, 1) => Some("Denverton"),
        (6, 102, 3) => Some("Cannon Lake-U"),
        (6, 117, 10) => Some("Spreadtrum"),
        (6, 122, 1) => Some("Gemini Lake-D"),
        (6, 122, 8) => Some("GoldmontPlus"),
        (6, 126, 5) => Some("IceLakeY"),
        (6, 138, 1) => Some("Lakefield"),
        (6, 140, 1 | 2) => Some("TigerLake-U"),
        (6, 141, 1) => Some("TigerLake-H"),
        (6, 142, 9 | 10) => Some("KabyLake"),
        (6, 142, 11) => Some("WhiskeyLake"),
        (6, 142, 12) => Some("CometLake-U"),
        (6, 151, 2) => Some("AlderLake-S/HX"),
        (6, 151, 5) => Some("AlderLake-S"),
        (6, 154, 3) => Some("AlderLake-P/H"),
        (6, 154, 4) => Some("AlderLake-U"),
        (6, 156, 0) => Some("JasperLake"),
        (6, 158, 9) => Some("KabyLakeG"),
        (6, 158, 10..=13) => Some("CoffeeLake"),
        (6, 165, 2 | 4) => Some("CometLake"),
        (6, 165, 5) => Some("CometLake-S"),
        (6, 166, 0) => Some("CometLake"),
        (6, 167, 1) => Some("RocketLake"),
        (6, 170, 4) => Some("MeteorLake"),
        (6, 181, 0) => Some("ArrowLake-U"),
        (6, 183, 1) => Some("RaptorLake-HX"),
        (6, 186, 2) => Some("RaptorLake"),
        (6, 186, 3) => Some("RaptorLake-U"),
        (6, 189, 1) => Some("LunarLake"),
        (6, 190, 0) => Some("AlderLake-N"),
        (6, 198, 2) => Some("ArrowLake-HX"),
        (6, 204, 2) => Some("PantherLake"),
        _ => None,
    }
}

pub const fn mchbar_address_mask(pci_device_id: u16) -> Option<u64> {
    match pci_device_id {
        // Kaby Lake-U/R, Coffee Lake-H, Comet Lake-H, Comet Lake-U (4-core 0x9B61, 2-core 0x9B71)
        0x5914 | 0x3EC4 | 0x9B54 | 0x9B61 | 0x9B71 => Some(MCHBAR_ADDRESS_MASK_39_15),
        // Tiger Lake
        0x9A14 => Some(MCHBAR_ADDRESS_MASK_39_17),
        // Alder Lake, Raptor Lake, Meteor Lake, Arrow Lake-U/H
        0x4601 | 0x4602 | 0x4621 | 0x4641 | 0x4660 | 0x4668 | 0x4648 | 0xA703 | 0x4640
        | 0x4630 | 0xA700 | 0xA740 | 0xA704 | 0xA702 | 0xA706 | 0xA707 | 0xA708 | 0xA716
        | 0xA718 | 0x7D21 | 0x7D22 | 0x7D23 | 0x7D24 | 0x7D01 | 0x7D02 | 0x7D14 | 0x7D06
        | 0x7D20 | 0x7D30 => Some(MCHBAR_ADDRESS_MASK_42_17),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_comet_lake_u_from_cpuinfo() {
        let sample = "\
processor\t: 0
vendor_id\t: GenuineIntel
cpu family\t: 6
model\t\t: 142
stepping\t: 12

processor\t: 1
vendor_id\t: AuthenticAMD
";
        let (cpuid, name) = detect_cpu_from_str(sample).expect("should detect CometLake-U");
        assert_eq!(
            cpuid,
            CpuId {
                family: 6,
                model: 142,
                stepping: 12
            }
        );
        assert_eq!(name, "CometLake-U");
        assert!(!uses_fixed_dram_energy_unit(cpuid));
    }

    #[test]
    fn rejects_non_intel_vendor() {
        let sample = "\
processor\t: 0
vendor_id\t: AuthenticAMD
cpu family\t: 25
model\t\t: 33
stepping\t: 0
";
        assert!(matches!(
            detect_cpu_from_str(sample),
            Err(CpuError::UnsupportedVendor { .. })
        ));
    }

    #[test]
    fn mchbar_allowlist_covers_comet_lake_u_variants() {
        assert_eq!(mchbar_address_mask(0x9B61), Some(MCHBAR_ADDRESS_MASK_39_15));
        assert_eq!(mchbar_address_mask(0x9B71), Some(MCHBAR_ADDRESS_MASK_39_15));
        assert_eq!(mchbar_address_mask(0x9A14), Some(MCHBAR_ADDRESS_MASK_39_17));
        assert_eq!(mchbar_address_mask(0x7D21), Some(MCHBAR_ADDRESS_MASK_42_17));
        assert_eq!(mchbar_address_mask(0x0000), None);
    }
}
