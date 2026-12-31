//! Human-readable formatting helpers shared across client crates.

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

/// Formats a byte count into a human-readable Russian unit string (`Б`, `КБ`, `МБ`, `ГБ`).
#[must_use]
pub fn format_human_bytes(bytes: u64) -> String {
    if bytes < KIB {
        return format!("{bytes} Б");
    }
    if bytes < MIB {
        let tenths = ((bytes as f64 / KIB as f64) * 10.0).round() as u64;
        if tenths >= 10_240 {
            return "1 МБ".to_string();
        }
        return format_tenths(tenths, "КБ");
    }
    if bytes < GIB {
        let tenths = ((bytes as f64 / MIB as f64) * 10.0).round() as u64;
        if tenths >= 10_240 {
            return "1 ГБ".to_string();
        }
        return format_tenths(tenths, "МБ");
    }
    let tenths = ((bytes as f64 / GIB as f64) * 10.0).round() as u64;
    format_tenths(tenths, "ГБ")
}

fn format_tenths(tenths: u64, unit: &str) -> String {
    if tenths.is_multiple_of(10) {
        format!("{} {unit}", tenths / 10)
    } else {
        format!("{}.{} {unit}", tenths / 10, tenths % 10)
    }
}

#[cfg(test)]
mod tests {
    use super::format_human_bytes;

    #[test]
    fn formats_byte_boundaries_and_unit_promotions() {
        assert_eq!(format_human_bytes(0), "0 Б");
        assert_eq!(format_human_bytes(512), "512 Б");
        assert_eq!(format_human_bytes(1023), "1023 Б");
        assert_eq!(format_human_bytes(1024), "1 КБ");
        assert_eq!(format_human_bytes(1025), "1 КБ");
        assert_eq!(format_human_bytes(1536), "1.5 КБ");
        assert_eq!(format_human_bytes(1_048_575), "1 МБ");
        assert_eq!(format_human_bytes(104_857_600), "100 МБ");
        assert_eq!(format_human_bytes(144_542_436), "137.8 МБ");
        assert_eq!(format_human_bytes(1_073_741_823), "1 ГБ");
        assert_eq!(format_human_bytes(1_073_741_824), "1 ГБ");
        assert_eq!(format_human_bytes(1_610_612_736), "1.5 ГБ");
        assert_eq!(format_human_bytes(2_684_354_560), "2.5 ГБ");
    }
}
